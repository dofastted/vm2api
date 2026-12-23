/**
 * CRAG release package checks for scripts/fetch-payload.mjs: a bounded tar reader and the signature,
 * hash and ELF verifier. Build and release run before any kin-gateway exists, so this stays in
 * JavaScript; the gateway has its own copy of the same rules (crates/control-plane/vm2-crag).
 */
import crypto from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'
import { Transform, Writable } from 'node:stream'

const coded = (code, message) => Object.assign(new Error(message), { code })
const CRAG_V2_ENTRY = 'crag-v2'
const CRAG_V2_CAPS = Object.freeze(['official_full', 'zero', 'cancel', 'telemetry', 'unix_socket_envelope'])
const CRAG_CLAUDE_DIR_RE = /^claude-code-(\d+\.\d+\.\d+(?:-[A-Za-z0-9.]+)?)$/
const CRAG_CLAUDE_PATH_RE = /^claude-code-(\d+\.\d+\.\d+(?:-[A-Za-z0-9.]+)?)\/claude$/

// Release archive limits.
const MAX_ARCHIVE = 512 * 1024 * 1024
const MAX_EXPANDED = 768 * 1024 * 1024
const MAX_MEMBERS = 64

function limitBytes(max, code, expected = 0, sha256 = '') {
  let size = 0
  const hash = sha256 && crypto.createHash('sha256')
  return new Transform({
    transform(chunk, encoding, done) {
      size += chunk.length
      if (size > max) return done(coded(code, '内核下载或解压大小超限'))
      if (hash) hash.update(chunk)
      done(null, chunk)
    },
    flush(done) {
      if (expected && size !== expected) return done(coded('kernel_size_mismatch', '内核下载大小不匹配'))
      if (hash && hash.digest('hex') !== sha256) return done(coded('crag_v2_digest_mismatch', 'CRAG 发行包摘要不匹配'))
      done()
    },
  })
}

const CRAG_TAR_BASE_FILES = new Set([
  'manifest.json',
  'crag-v2',
  'crag-v2.payload.enc',
  'crag-license-public.pem',
  'kernel.json.example',
  'unpack-note.md',
  'LICENSES.txt',
  'LICENSE.txt',
])

const CRAG_TAR_CLAUDE_FILES = new Set(['claude', 'LICENSE.md', 'THIRD_PARTY_NOTICES.txt'])

// Parse the bounded ustar stream ourselves. No external extractor ever sees an
// unchecked name, link, extension record, device, duplicate, or numeric size.
class PackageTar extends Writable {
  constructor(root, asset) {
    super()
    this.wrapper = asset.slice(0, -'.tar.gz'.length)
    this.root = root
    this.header = Buffer.alloc(512)
    this.used = 0
    this.remaining = 0
    this.padding = 0
    this.fd = null
    this.names = new Set()
    this.zeros = 0
    this.total = 0
    this.layout = null
    this.claudeDir = null
  }
  number(header, start, length) {
    const value = header
      .subarray(start, start + length)
      .toString('ascii')
      .replace(/\0.*$/, '')
      .trim()
    if (!/^[0-7]+$/.test(value)) throw coded('crag_v2_archive_invalid', 'CRAG tar 数值无效')
    const parsed = Number.parseInt(value, 8)
    if (!Number.isSafeInteger(parsed)) throw coded('crag_v2_archive_invalid', 'CRAG tar 数值超限')
    return parsed
  }
  begin() {
    const h = this.header
    if (h.every((byte) => byte === 0)) {
      this.zeros++
      return
    }
    if (this.zeros) throw coded('crag_v2_archive_invalid', 'CRAG tar 结束标记无效')
    const checksum = this.number(h, 148, 8)
    let sum = 0
    for (let i = 0; i < 512; i++) sum += i >= 148 && i < 156 ? 32 : h[i]
    if (sum !== checksum) throw coded('crag_v2_archive_invalid', 'CRAG tar 校验失败')
    const field = (start, size) =>
      h
        .subarray(start, start + size)
        .toString('utf8')
        .replace(/\0.*$/, '')
    if (!['ustar', 'ustar '].includes(field(257, 6)) && !h.subarray(257, 263).every((byte) => byte === 0))
      throw coded('crag_v2_archive_invalid', 'CRAG tar 格式无效')
    const prefix = field(345, 155)
    let name = `${prefix ? `${prefix}/` : ''}${field(0, 100)}`
    if (name.startsWith('./')) name = name.slice(2)
    const type = h[156]
    const directory = type === 53
    if (directory && name.endsWith('/')) name = name.slice(0, -1)
    if (directory && name === '') name = '.'
    if ((type !== 0 && type !== 48 && !directory) || field(157, 100))
      throw coded('crag_v2_archive_invalid', 'CRAG tar 不允许链接、扩展或特殊文件')
    if (
      name !== '.' &&
      (!/^[A-Za-z0-9_.\/-]+$/.test(name) ||
        name.startsWith('/') ||
        name.split('/').some((part) => !part || part === '.' || part === '..'))
    )
      throw coded('crag_v2_archive_invalid', 'CRAG tar 路径不安全')
    if (name === '.' && !directory) throw coded('crag_v2_archive_invalid', 'CRAG tar 根路径无效')
    const wrapper = this.wrapper
    if (name !== '.') {
      const wrapped = name === wrapper || name.startsWith(`${wrapper}/`)
      const layout = wrapped ? 'wrapped' : 'bare'
      if (this.layout && this.layout !== layout)
        throw coded('crag_v2_archive_invalid', 'CRAG tar 不能混用不同发行根目录')
      this.layout = layout
      if (name === wrapper) {
        if (!directory) throw coded('crag_v2_archive_invalid', 'CRAG 发行根必须是目录')
        name = '.'
      } else if (wrapped) name = name.slice(wrapper.length + 1)
    }
    let allowed = false
    if (directory) {
      if (name === '.') {
        allowed = true
      } else if (CRAG_CLAUDE_DIR_RE.test(name)) {
        if (this.claudeDir && this.claudeDir !== name) {
          throw coded('crag_v2_archive_invalid', 'CRAG tar 不能包含多个官方 Claude 版本目录')
        }
        this.claudeDir = name
        allowed = true
      }
    } else if (CRAG_TAR_BASE_FILES.has(name)) {
      allowed = true
    } else {
      const parts = name.split('/')
      if (parts.length === 2 && CRAG_CLAUDE_DIR_RE.test(parts[0]) && CRAG_TAR_CLAUDE_FILES.has(parts[1])) {
        if (this.claudeDir && this.claudeDir !== parts[0]) {
          throw coded('crag_v2_archive_invalid', 'CRAG tar 不能包含多个官方 Claude 版本目录')
        }
        this.claudeDir = parts[0]
        allowed = true
      }
    }
    if (!allowed) throw coded('crag_v2_archive_invalid', 'CRAG tar 包含非官方发行成员')
    if (this.names.has(name) || this.names.size >= MAX_MEMBERS)
      throw coded('crag_v2_archive_invalid', 'CRAG tar 成员重复或过多')
    this.names.add(name)
    const size = this.number(h, 124, 12)
    const mode = this.number(h, 100, 8)
    const memberLimit = CRAG_CLAUDE_PATH_RE.test(name)
      ? MAX_ARCHIVE
      : name === 'crag-v2.payload.enc'
        ? 128 * 1024 * 1024
        : name === 'crag-v2'
          ? 32 * 1024 * 1024
          : 1024 * 1024
    if ((directory && size) || size > memberLimit || mode & 0o7000)
      throw coded('crag_v2_archive_invalid', 'CRAG tar 成员大小或权限无效')
    this.total += size
    if (this.total > MAX_EXPANDED) throw coded('crag_v2_archive_invalid', 'CRAG tar 解压大小超限')
    const target = path.join(this.root, name)
    if (directory) fs.mkdirSync(target, { recursive: true, mode: 0o755 })
    else {
      fs.mkdirSync(path.dirname(target), { recursive: true, mode: 0o755 })
      this.fd = fs.openSync(target, 'wx', mode & 0o111 ? 0o755 : 0o644)
    }
    this.remaining = size
    this.padding = (512 - (size % 512)) % 512
    if (!size && this.fd !== null) {
      fs.closeSync(this.fd)
      this.fd = null
    }
  }
  _write(chunk, encoding, done) {
    try {
      let offset = 0
      while (offset < chunk.length) {
        if (this.remaining) {
          const count = Math.min(this.remaining, chunk.length - offset)
          let written = 0
          while (written < count) written += fs.writeSync(this.fd, chunk, offset + written, count - written)
          offset += count
          this.remaining -= count
          if (!this.remaining) {
            fs.closeSync(this.fd)
            this.fd = null
          }
        } else if (this.padding) {
          const count = Math.min(this.padding, chunk.length - offset)
          offset += count
          this.padding -= count
        } else {
          const count = Math.min(512 - this.used, chunk.length - offset)
          chunk.copy(this.header, this.used, offset, offset + count)
          offset += count
          this.used += count
          if (this.used === 512) {
            this.used = 0
            this.begin()
          }
        }
      }
      done()
    } catch (error) {
      done(error)
    }
  }
  _final(done) {
    done(
      this.remaining || this.padding || this.used || this.zeros < 2
        ? coded('crag_v2_archive_invalid', 'CRAG tar 下载不完整')
        : null,
    )
  }
  _destroy(error, done) {
    if (this.fd !== null) {
      fs.closeSync(this.fd)
      this.fd = null
    }
    done(error)
  }
}

export function extractCragArchive(stage, asset) {
  return [limitBytes(MAX_EXPANDED, 'crag_v2_archive_invalid'), new PackageTar(stage, asset)]
}

function resolveManifestClaudePath(manifest) {
  if (!manifest || typeof manifest !== 'object' || Array.isArray(manifest)) return null
  const official = manifest.officialClaude
  if (official != null) {
    if (typeof official !== 'object' || Array.isArray(official)) return null
    const rawPath = official.path
    if (typeof rawPath !== 'string') return null
    const match = CRAG_CLAUDE_PATH_RE.exec(rawPath)
    if (!match) return null
    const version = match[1]
    if (official.version != null) {
      if (typeof official.version !== 'string' || official.version !== version) return null
    }
    return { path: rawPath, dir: `claude-code-${version}`, version }
  }
  const shaMap = manifest.sha256
  if (!shaMap || typeof shaMap !== 'object' || Array.isArray(shaMap)) return null
  const matches = []
  for (const rel of Object.keys(shaMap)) {
    const match = CRAG_CLAUDE_PATH_RE.exec(rel)
    if (match) matches.push({ path: rel, dir: `claude-code-${match[1]}`, version: match[1] })
  }
  return matches.length === 1 ? matches[0] : null
}

function decodeLicenseBytes(value, length) {
  if (typeof value !== 'string' || !/^[A-Za-z0-9_-]+$/.test(value)) throw new Error('crag_license_invalid')
  const bytes = Buffer.from(value, 'base64url')
  if ((length != null && bytes.length !== length) || bytes.toString('base64url') !== value)
    throw new Error('crag_license_invalid')
  return bytes
}

function listCragV2Files(dir, prefix = '') {
  const rows = []
  let names = []
  try {
    names = fs.readdirSync(dir)
  } catch {
    return { ok: false, code: 'crag_v2_package_missing', error: 'CRAG v2 package directory is missing' }
  }
  for (const name of names) {
    const rel = prefix ? `${prefix}/${name}` : name
    if (rel.split('/').some((part) => part === '..' || part === '')) {
      return { ok: false, code: 'crag_v2_manifest_invalid', error: `CRAG v2 path is unsafe: ${rel}` }
    }
    const abs = path.join(dir, name)
    let st
    try {
      st = fs.lstatSync(abs)
    } catch {
      return { ok: false, code: 'crag_v2_package_missing', error: `CRAG v2 package missing ${rel}` }
    }
    if (st.isSymbolicLink()) {
      return { ok: false, code: 'crag_v2_symlink', error: `CRAG v2 package symlink is not allowed: ${rel}` }
    }
    if (st.isDirectory()) {
      const nested = listCragV2Files(abs, rel)
      if (nested.ok === false) return nested
      rows.push(...nested)
    } else if (st.isFile()) rows.push(rel)
    else
      return {
        ok: false,
        code: 'crag_v2_manifest_invalid',
        error: `CRAG v2 package member is not a regular file: ${rel}`,
      }
  }
  return rows
}

function safeCragMemberPath(rel) {
  return (
    !rel.includes('\\') &&
    !rel.includes('\0') &&
    !rel.includes(':') &&
    rel.split('/').every((part) => part && part !== '.' && part !== '..')
  )
}

// Members are hashed once per verification: size and the ELF header come from the same read.
function memberDigest(file) {
  const fd = fs.openSync(file, 'r')
  try {
    const hash = crypto.createHash('sha256')
    const buf = Buffer.allocUnsafe(4 * 1024 * 1024)
    let head = null
    let size = 0
    for (;;) {
      const n = fs.readSync(fd, buf, 0, buf.length, null)
      if (n <= 0) break
      if (!head) head = Buffer.from(buf.subarray(0, Math.min(n, 64)))
      hash.update(n === buf.length ? buf : buf.subarray(0, n))
      size += n
    }
    return { size, head: head || Buffer.alloc(0), digest: hash.digest('hex') }
  } finally {
    fs.closeSync(fd)
  }
}

export function verifyCragV2Tree(dir, { arch, expectedIssuerPublicKeyId = null, expectedPayloadKeyId = null } = {}) {
  const targetArch = arch
  try {
    const root = fs.lstatSync(dir)
    if (root.isSymbolicLink())
      return { ok: false, code: 'crag_v2_symlink', error: 'CRAG v2 package root must not be a symlink' }
    if (!root.isDirectory())
      return { ok: false, code: 'crag_v2_package_missing', error: 'CRAG v2 package root must be a directory' }
  } catch {
    return { ok: false, code: 'crag_v2_package_missing', error: 'CRAG v2 package directory is missing' }
  }
  const listed = listCragV2Files(dir)
  if (listed.ok === false) return listed
  let manifest
  try {
    manifest = JSON.parse(fs.readFileSync(path.join(dir, 'manifest.json'), 'utf8'))
  } catch {
    return { ok: false, code: 'crag_v2_manifest_invalid', error: 'CRAG v2 manifest.json is missing or invalid' }
  }
  if (!manifest || typeof manifest !== 'object' || Array.isArray(manifest)) {
    return { ok: false, code: 'crag_v2_manifest_invalid', error: 'CRAG v2 manifest must be an object' }
  }
  if (manifest.family !== 'crag' || manifest.version !== 'v2') {
    return { ok: false, code: 'crag_v2_manifest_invalid', error: 'CRAG v2 manifest family/version mismatch' }
  }
  if (!['amd64', 'arm64'].includes(manifest.arch) || manifest.arch !== targetArch) {
    return {
      ok: false,
      code: 'crag_v2_arch_mismatch',
      error: `CRAG v2 arch ${manifest.arch} does not match ${targetArch}`,
    }
  }
  const v6 = manifest.kernel_generation === 6 || /^6\./.test(manifest.software_version)
  if (
    targetArch === 'arm64' &&
    v6 &&
    (manifest.target !== 'aarch64-unknown-linux-gnu' ||
      manifest.elf?.machine !== 183 ||
      manifest.officialClaude?.elf?.machine !== 183)
  ) {
    return { ok: false, code: 'crag_v2_arch_mismatch', error: 'CRAG 6 requires Linux ARM64 binaries' }
  }
  if (manifest.encrypted !== true || manifest.runtime !== 'native' || manifest.entrypoint !== CRAG_V2_ENTRY) {
    return {
      ok: false,
      code: 'crag_v2_manifest_invalid',
      error: 'CRAG v2 requires runtime=native and entrypoint=crag-v2',
    }
  }
  if (!Array.isArray(manifest.capabilities) || CRAG_V2_CAPS.some((cap) => !manifest.capabilities.includes(cap))) {
    return { ok: false, code: 'crag_v2_capabilities', error: 'CRAG v2 manifest is missing required capabilities' }
  }
  if (!manifest.sha256 || typeof manifest.sha256 !== 'object' || Array.isArray(manifest.sha256)) {
    return { ok: false, code: 'crag_v2_manifest_invalid', error: 'CRAG v2 manifest sha256 map is missing' }
  }
  const claude = resolveManifestClaudePath(manifest)
  if (!claude) {
    return {
      ok: false,
      code: 'crag_v2_manifest_invalid',
      error: 'CRAG v2 manifest officialClaude path is missing or invalid',
    }
  }
  const officialObj =
    manifest.officialClaude && typeof manifest.officialClaude === 'object' && !Array.isArray(manifest.officialClaude)
      ? manifest.officialClaude
      : null
  const unbundledOfficial = Boolean(officialObj && officialObj.bundled === false)
  if ((v6 || targetArch === 'arm64') && !officialObj) {
    return { ok: false, code: 'crag_v2_manifest_invalid', error: 'Missing signed officialClaude' }
  }
  if (unbundledOfficial) {
    return { ok: false, code: 'crag_v2_manifest_invalid', error: 'CRAG v2 encrypted package authorization is invalid' }
  }
  const expected = new Set(Object.keys(manifest.sha256))
  const requiredMembers = [CRAG_V2_ENTRY, claude.path, 'crag-license-public.pem', 'crag-v2.payload.enc']
  for (const required of requiredMembers) {
    if (!expected.has(required)) {
      return { ok: false, code: 'crag_v2_manifest_invalid', error: `CRAG v2 manifest does not hash ${required}` }
    }
  }
  // Ensure the manifest references at most one `claude-code-<semver>` directory.
  for (const rel of expected) {
    if (rel.startsWith('claude-code-') && !rel.startsWith(`${claude.dir}/`)) {
      return {
        ok: false,
        code: 'crag_v2_manifest_invalid',
        error: `CRAG v2 manifest mixes multiple official Claude versions: ${rel}`,
      }
    }
  }
  const present = new Set(listed.filter((rel) => rel !== 'manifest.json'))
  for (const rel of expected) {
    if (!safeCragMemberPath(rel)) {
      return { ok: false, code: 'crag_v2_manifest_invalid', error: `CRAG v2 manifest path is unsafe: ${rel}` }
    }
    if (!/^[a-f0-9]{64}$/.test(manifest.sha256[rel])) {
      return { ok: false, code: 'crag_v2_manifest_invalid', error: 'CRAG v2 hashes must be lowercase SHA-256' }
    }
    if (
      rel === 'crag-v2-core' ||
      /(?:^|\/)(?:src|node_modules)(?:\/|$)/.test(rel) ||
      /\.(?:[cm]?js|rs|pem\.key)$/.test(rel) ||
      /(?:private|payload-key|crag-license(?:\.exe)?$)/i.test(rel)
    ) {
      return {
        ok: false,
        code: 'crag_v2_manifest_invalid',
        error: 'CRAG v2 package contains prohibited plaintext or supplier material',
      }
    }
    if (!present.has(rel)) return { ok: false, code: 'crag_v2_hash_mismatch', error: `CRAG v2 package missing ${rel}` }
  }
  for (const rel of present) {
    if (!expected.has(rel)) {
      return { ok: false, code: 'crag_v2_hash_mismatch', error: `CRAG v2 package has unlisted file ${rel}` }
    }
    const file = path.join(dir, rel)
    const { digest, head: body, size } = memberDigest(file)
    if (digest !== manifest.sha256[rel]) {
      return { ok: false, code: 'crag_v2_hash_mismatch', error: `CRAG v2 hash mismatch: ${rel}` }
    }
    const requiredElf = rel === CRAG_V2_ENTRY || rel === claude.path
    if (requiredElf || body.subarray(0, 4).equals(Buffer.from([0x7f, 0x45, 0x4c, 0x46]))) {
      if (!requiredElf)
        return {
          ok: false,
          code: 'crag_v2_manifest_invalid',
          error: 'CRAG v2 may only ship the native bootstrap and separate official Claude executables',
        }
      if (
        size < 64 ||
        body.length < 64 ||
        body.readUInt32BE(0) !== 0x7f454c46 ||
        body[4] !== 2 ||
        body[5] !== 1 ||
        body[6] !== 1 ||
        ![2, 3].includes(body.readUInt16LE(16))
      ) {
        return { ok: false, code: 'crag_v2_elf_invalid', error: `CRAG v2 requires a Linux ELF64 executable: ${rel}` }
      }
      const machine = body.readUInt16LE(18)
      if (machine !== (manifest.arch === 'amd64' ? 62 : 183)) {
        return {
          ok: false,
          code: 'crag_v2_arch_mismatch',
          error: `CRAG v2 ELF machine does not match ${manifest.arch}: ${rel}`,
        }
      }
      if (requiredElf && !(fs.statSync(file).mode & 0o111)) {
        return { ok: false, code: 'crag_v2_elf_invalid', error: `CRAG v2 executable permission is missing: ${rel}` }
      }
    }
  }
  try {
    const auth = manifest.authorization
    const payload = manifest.payload
    const pem = fs.readFileSync(path.join(dir, 'crag-license-public.pem'), 'utf8')
    if (!/^-----BEGIN PUBLIC KEY-----\s+[A-Za-z0-9+/=\r\n]+-----END PUBLIC KEY-----\s*$/.test(pem))
      throw new Error('public key')
    const pub = crypto.createPublicKey(pem)
    const raw = pub.export({ format: 'der', type: 'spki' }).subarray(-32)
    if (
      pub.asymmetricKeyType !== 'ed25519' ||
      auth?.scheme !== 'ed25519-x25519-v1' ||
      auth.product !== 'crag-v2' ||
      !decodeLicenseBytes(auth.public_key, 32).equals(raw) ||
      auth.public_key_id !== crypto.createHash('sha256').update(raw).digest('hex') ||
      payload?.path !== 'crag-v2.payload.enc' ||
      payload.format !== 'CRAGV2E1' ||
      payload.algorithm !== 'aes-256-gcm' ||
      ![payload.key_id, payload.plaintext_sha256, payload.ciphertext_sha256].every(
        (value) => typeof value === 'string' && /^[a-f0-9]{64}$/.test(value),
      ) ||
      payload.ciphertext_sha256 !== manifest.sha256[payload.path]
    )
      throw new Error('metadata')
    if (expectedIssuerPublicKeyId && auth.public_key_id !== expectedIssuerPublicKeyId) {
      return {
        ok: false,
        code: 'crag_v2_identity_mismatch',
        error: 'CRAG v2 issuer public key id does not match expected identity',
      }
    }
    if (expectedPayloadKeyId && payload.key_id !== expectedPayloadKeyId) {
      return {
        ok: false,
        code: 'crag_v2_identity_mismatch',
        error: 'CRAG v2 payload key id does not match expected identity',
      }
    }
    // Header only: the member loop above already hashed it against the manifest.
    const { head, size } = memberDigest(path.join(dir, payload.path))
    if (size <= 36 || head.subarray(0, 8).toString('ascii') !== 'CRAGV2E1') throw new Error('payload')
    const signed = {
      product: 'crag-v2',
      format: payload.format,
      algorithm: payload.algorithm,
      key_id: payload.key_id,
      plaintext_sha256: payload.plaintext_sha256,
      ciphertext_sha256: payload.ciphertext_sha256,
    }
    if (
      !crypto.verify(
        null,
        Buffer.concat([Buffer.from('CRAG-PAYLOAD-V1\0'), Buffer.from(JSON.stringify(signed))]),
        pub,
        decodeLicenseBytes(payload.signature, 64),
      )
    )
      throw new Error('signature')
    const official = manifest.officialClaude
    if (official && typeof official === 'object') {
      if (official.bundled !== undefined && official.bundled !== true) {
        throw new Error('official_claude_unbundled')
      }
      const expectedSha = manifest.sha256[claude.path]
      const signedBundle = v6 || targetArch === 'arm64' || official.bundled === true
      if (signedBundle || official.sha256 !== undefined || official.signature !== undefined) {
        if (
          typeof official.sha256 !== 'string' ||
          !/^[a-f0-9]{64}$/.test(official.sha256) ||
          official.sha256 !== expectedSha
        ) {
          throw new Error('official_claude_sha256')
        }
        if (official.signature == null || typeof official.signature !== 'string') {
          throw new Error('official_claude_signature')
        }
        const signedOfficial = {
          product: 'crag-v2',
          arch: manifest.arch,
          version: claude.version,
          path: claude.path,
          sha256: expectedSha,
        }
        if (
          !crypto.verify(
            null,
            Buffer.concat([Buffer.from('CRAG-OFFICIAL-CLAUDE-V1\0'), Buffer.from(JSON.stringify(signedOfficial))]),
            pub,
            decodeLicenseBytes(official.signature, 64),
          )
        )
          throw new Error('official_claude_signature')
      }
    }
  } catch {
    return { ok: false, code: 'crag_v2_manifest_invalid', error: 'CRAG v2 encrypted package authorization is invalid' }
  }
  return {
    ok: true,
    manifest,
    claudePath: claude.path,
    claudeVersion: claude.version,
  }
}
