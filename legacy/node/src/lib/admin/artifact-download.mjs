import crypto from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'
import zlib from 'node:zlib'
import { artifactArch, cragIssuerPin, nativeCragArch, cragArchive, resolveArtifactBrokerOrigin, validateArtifactGrantResponse } from './artifact-grant.mjs'

export const CRAGGEMINI_REQUIRED_ASSETS = Object.freeze([
  'craggemini',
  'craggemini.payload.enc',
  'libagy_bridge.so',
  'crag-license-public.pem',
  'manifest.json',
])

export const CRAG_REQUIRED_ASSETS = Object.freeze([cragArchive()])
export const KERNEL_CRAG_RELEASE_ASSET = 'kin-kernel-crag'
export const CRAG_OPTIONAL_ASSETS = Object.freeze(['manifest.json', KERNEL_CRAG_RELEASE_ASSET])

const CRAG_TAG_RE = /^payload-\d{4}\.\d{2}\.\d{2}-crag-(\d+\.\d+\.\d+(?:-legacy)?)$/
const GEMINI_TAG_RE = /^payload-\d{4}\.\d{2}\.\d{2}-gemini-(\d+\.\d+\.\d+(?:-rc\.\d+)?)$/
const HEX64_RE = /^[a-f0-9]{64}$/
const SEMVER_RE = /^(\d+)\.(\d+)\.(\d+)(?:-(rc)\.(\d+)|-(legacy))?$/

const failure = (code, status = 502) => Object.assign(new Error(code), { code, status })

const specs = {
  crag: {
    prefix: 'crag',
    file: '../vm/crag-subscription.mjs',
    factory: 'createCragSubscription',
  },
  craggemini: {
    prefix: 'gemini',
    file: '../gemini/subscription.mjs',
    factory: 'createGeminiCragSubscription',
  },
}

function compareSemverDesc(left, right) {
  const a = SEMVER_RE.exec(String(left || ''))
  const b = SEMVER_RE.exec(String(right || ''))
  if (!a && !b) return String(right || '').localeCompare(String(left || ''))
  if (!a) return 1
  if (!b) return -1
  const ta = [Number(a[1]), Number(a[2]), Number(a[3]), a[4] ? 0 : a[6] ? 1 : 2, a[5] ? Number(a[5]) : 0]
  const tb = [Number(b[1]), Number(b[2]), Number(b[3]), b[4] ? 0 : b[6] ? 1 : 2, b[5] ? Number(b[5]) : 0]
  for (let i = 0; i < ta.length; i++) {
    if (ta[i] !== tb[i]) return tb[i] - ta[i]
  }
  return 0
}

export function readArtifactIssuer(projectRoot, product, arch = nativeCragArch, descriptor = null) {
  const spec = specs[product]
  if (!spec) throw failure('artifact_product_invalid', 400)
  try {
    descriptor ??= JSON.parse(fs.readFileSync(path.join(projectRoot, 'deploy/payload.json'), 'utf8'))
    const auth =
      product === 'crag'
        ? descriptor.crag_authorization
        : descriptor.geminiPublicKeyPin?.issuer_public_key_pem
          ? descriptor.geminiPublicKeyPin
          : descriptor.geminiDefaultLinuxAmd64
    const pem = auth?.issuer_public_key_pem
    const key = crypto.createPublicKey(pem)
    if (key.asymmetricKeyType !== 'ed25519') throw failure('artifact_authority_unconfigured', 503)
    const raw = Buffer.from(key.export({ format: 'jwk' }).x, 'base64url')
    const pemSha =
      product === 'crag'
        ? (arch === 'arm64' ? descriptor.cragDefaultLinuxArm64 : descriptor.cragDefaultLinuxAmd64)?.issuer_public_key_sha256 || cragIssuerPin(descriptor, arch)
        : descriptor.geminiPublicKeyPin?.['crag-license-public.pem']?.sha256 ||
          descriptor.geminiDefaultLinuxAmd64?.assets?.['crag-license-public.pem']?.sha256
    if (
      raw.length !== 32 ||
      crypto.createHash('sha256').update(raw).digest('hex') !== auth.issuer_public_key_id ||
      (pemSha && crypto.createHash('sha256').update(pem).digest('hex') !== pemSha)
    ) {
      throw failure('artifact_authority_unconfigured', 503)
    }
    return key
  } catch {
    throw failure('artifact_authority_unconfigured', 503)
  }
}

export async function getPurchasedArtifactBroker(
  projectRoot,
  product,
  { subscription, fetchImpl = globalThis.fetch, brokerUrl = null, arch = artifactArch(product) } = {},
) {
  const spec = specs[product]
  if (!spec) throw failure('artifact_product_invalid', 400)
  if (!subscription) {
    const module = await import(spec.file)
    subscription = module[spec.factory]({ projectRoot, fetchImpl })
  }
  if (typeof subscription?.requestArtifactGrant !== 'function') throw failure(`${spec.prefix}_purchase_required`, 403)
  const issued = await subscription.requestArtifactGrant({ arch, forceRefresh: true })
  const raw = String(issued?.grant || '').split('.')[1]
  let hostId
  try {
    hostId = JSON.parse(Buffer.from(raw, 'base64url').toString('utf8')).host_id
  } catch {
    throw failure('artifact_grant_invalid')
  }
  const expectedBrokerUrl = resolveArtifactBrokerOrigin(brokerUrl)
  const validated = validateArtifactGrantResponse(issued, {
    product,
    hostId,
    arch,
    publicKey: readArtifactIssuer(projectRoot, product, arch.slice(6)),
    expectedBrokerUrl,
  })
  return {
    arch: validated.arch,
    brokerUrl: validated.broker_url,
    token: validated.grant,
    expiresAt: validated.expires_at,
    jti: validated.jti,
  }
}

function normalizeCatalogRelease(product, row, arch) {
  if (row?.arch !== undefined && row.arch !== arch) return null
  if (!row || typeof row !== 'object' || typeof row.tag !== 'string' || !row.assets || typeof row.assets !== 'object')
    return null
  if (product === 'craggemini') {
    const match = GEMINI_TAG_RE.exec(row.tag)
    if (!match) return null
    const assets = {}
    for (const name of CRAGGEMINI_REQUIRED_ASSETS) {
      const entry = row.assets[name]
      if (
        !entry ||
        !Number.isSafeInteger(entry.size) ||
        entry.size <= 0 ||
        typeof entry.sha256 !== 'string' ||
        !HEX64_RE.test(entry.sha256)
      ) {
        return null
      }
      assets[name] = { size: entry.size, sha256: entry.sha256 }
    }
    return {
      tag: row.tag,
      version: typeof row.version === 'string' && row.version ? row.version : match[1],
      channel: typeof row.channel === 'string' && row.channel ? row.channel : 'stable',
      assets,
    }
  }
  if (product === 'crag') {
    const match = CRAG_TAG_RE.exec(row.tag)
    if (!match || (row.channel !== undefined && row.channel !== 'stable')) return null
    const assets = {}
    const archive = cragArchive(arch.slice(6))
    const file = row.assets[archive]
    if (!file || !Number.isSafeInteger(file.size) || file.size <= 0 || typeof file.sha256 !== 'string' || !HEX64_RE.test(file.sha256))
      return null
    assets[archive] = { size: file.size, sha256: file.sha256 }
    for (const name of CRAG_OPTIONAL_ASSETS) {
      if (name === KERNEL_CRAG_RELEASE_ASSET && arch !== 'linux-amd64') continue
      const entry = row.assets[name]
      if (
        entry &&
        Number.isSafeInteger(entry.size) &&
        entry.size > 0 &&
        typeof entry.sha256 === 'string' &&
        HEX64_RE.test(entry.sha256)
      ) {
        assets[name] = { size: entry.size, sha256: entry.sha256 }
      }
    }
    return {
      tag: row.tag,
      version: match[1],
      channel: typeof row.channel === 'string' && row.channel ? row.channel : 'stable',
      ...(typeof row.manifest_sha256 === 'string' && HEX64_RE.test(row.manifest_sha256)
        ? { manifest_sha256: row.manifest_sha256 }
        : {}),
      assets,
    }
  }
  return null
}

export async function listPurchasedArtifactReleases(
  projectRoot,
  product,
  { subscription, fetchImpl = globalThis.fetch, broker = null, brokerUrl = null } = {},
) {
  const activeBroker =
    broker || (await getPurchasedArtifactBroker(projectRoot, product, { subscription, fetchImpl, brokerUrl }))
  const arch = activeBroker.arch || artifactArch(product)
  const response = await fetchImpl(
    `${activeBroker.brokerUrl}/v1/catalog?product=${encodeURIComponent(product)}&arch=${arch}`,
    {
      method: 'GET',
      redirect: 'error',
      signal: AbortSignal.timeout(8000),
      headers: {
        Authorization: `Bearer ${activeBroker.token}`,
        Accept: 'application/json',
        'User-Agent': 'vm2api-artifact-client/1.0',
      },
    },
  )
  if (!response.ok) {
    throw failure(
      response.status === 403 ? 'artifact_forbidden' : 'artifact_download_unavailable',
      response.status === 403 ? 403 : 502,
    )
  }
  const data = await response.json().catch(() => null)
  if (!data || data.ok !== true || !Array.isArray(data.releases) ||
      (data.arch !== undefined && data.arch !== arch) ||
      (data.product !== undefined && data.product !== product)) {
    throw failure('artifact_catalog_invalid', 502)
  }
  const releases = data.releases
    .map((row) => normalizeCatalogRelease(product, row, arch))
    .filter(Boolean)
    .sort((a, b) => compareSemverDesc(a.version, b.version) || b.tag.localeCompare(a.tag))
  return {
    product,
    arch,
    broker_url: activeBroker.brokerUrl,
    releases,
  }
}

async function presignWithBroker(broker, { product, tag, asset, ttlSeconds = 300 }, fetchImpl = globalThis.fetch) {
  const now = Math.floor(Date.now() / 1000)
  const ttl = Math.min(ttlSeconds, 900, broker.expiresAt - now)
  if (!Number.isSafeInteger(ttl) || ttl < 1) throw failure('artifact_grant_expired', 403)
  const response = await fetchImpl(`${broker.brokerUrl}/v1/presign`, {
    method: 'POST',
    redirect: 'error',
    signal: AbortSignal.timeout(8000),
    headers: {
      Authorization: `Bearer ${broker.token}`,
      'Content-Type': 'application/json',
      'User-Agent': 'vm2api-artifact-client/1.0',
    },
    body: JSON.stringify({ product, arch: broker.arch || artifactArch(product), tag, asset, ttl_seconds: ttl, mode: 'worker_signed' }),
  })
  if (!response.ok) {
    throw failure(
      response.status === 403
        ? 'artifact_forbidden'
        : response.status === 404
          ? 'artifact_not_found'
          : response.status === 410
            ? 'artifact_yanked'
            : 'artifact_download_unavailable',
      [403, 404, 410].includes(response.status) ? response.status : 502,
    )
  }
  const data = await response.json()
  let url
  try {
    url = new URL(data.url)
  } catch {
    throw failure('artifact_link_invalid')
  }
  const expires = Date.parse(data.expires_at)
  if (
    data.ok !== true ||
    (data.arch !== undefined && data.arch !== (broker.arch || artifactArch(product))) ||
    (data.product !== undefined && data.product !== product) ||
    (data.tag !== undefined && data.tag !== tag) ||
    (data.asset !== undefined && data.asset !== asset) ||
    data.route !== 'worker_signed' ||
    url.origin !== broker.brokerUrl ||
    url.username ||
    url.password ||
    url.search ||
    url.hash ||
    !/^\/v1\/signed\/[A-Za-z0-9_-]+\.[a-f0-9]{64}$/.test(url.pathname) ||
    !Number.isFinite(expires) ||
    expires > broker.expiresAt * 1000 ||
    expires > (now + ttl + 2) * 1000 ||
    expires <= Date.now()
  ) {
    throw failure('artifact_link_invalid')
  }
  return {
    tag,
    asset,
    url: url.href,
    expires_at: data.expires_at,
    ...(Number.isSafeInteger(data.size) && data.size > 0 ? { size: data.size } : {}),
    ...(typeof data.sha256 === 'string' && HEX64_RE.test(data.sha256) ? { sha256: data.sha256 } : {}),
  }
}

export async function createPurchasedArtifactLink(
  projectRoot,
  { product, tag, asset, ttlSeconds = 300 },
  options = {},
) {
  const broker = await getPurchasedArtifactBroker(projectRoot, product, options)
  return presignWithBroker(broker, { product, tag, asset, ttlSeconds }, options.fetchImpl || globalThis.fetch)
}

export async function createPurchasedArtifactBundleLinks(
  projectRoot,
  { product, tag, ttlSeconds = 300 },
  options = {},
) {
  if (product !== 'craggemini') throw failure('artifact_product_invalid', 400)
  const broker = await getPurchasedArtifactBroker(projectRoot, product, options)
  const fetchImpl = options.fetchImpl || globalThis.fetch
  const files = await Promise.all(
    CRAGGEMINI_REQUIRED_ASSETS.map((asset) =>
      presignWithBroker(broker, { product, tag, asset, ttlSeconds }, fetchImpl),
    ),
  )
  return {
    product,
    arch: artifactArch(product),
    tag,
    expires_at: files[0]?.expires_at,
    files,
  }
}

export async function openPurchasedArtifactStream(
  projectRoot,
  { product, tag, asset, timeoutMs = 10 * 60_000 },
  { subscription, fetchImpl = globalThis.fetch, broker = null, brokerUrl = null } = {},
) {
  const activeBroker =
    broker || (await getPurchasedArtifactBroker(projectRoot, product, { subscription, fetchImpl, brokerUrl }))
  const response = await fetchImpl(
    `${activeBroker.brokerUrl}/v1/download/${encodeURIComponent(product)}/${activeBroker.arch || artifactArch(product)}/${encodeURIComponent(tag)}/${encodeURIComponent(asset)}`,
    {
      method: 'GET',
      redirect: 'error',
      signal: AbortSignal.timeout(timeoutMs),
      headers: {
        Authorization: `Bearer ${activeBroker.token}`,
        Accept: 'application/octet-stream',
        'User-Agent': 'vm2api-artifact-client/1.0',
      },
    },
  )
  if (!response.ok) {
    throw failure(
      response.status === 403
        ? 'artifact_forbidden'
        : response.status === 404
          ? 'artifact_not_found'
          : response.status === 410
            ? 'artifact_yanked'
            : 'artifact_download_unavailable',
      [403, 404, 410].includes(response.status) ? response.status : 502,
    )
  }
  return { response, broker: activeBroker }
}

const MAX_PACKAGE_MEMBER_BYTES = 64 * 1024 * 1024
const MAX_SMALL_ASSET_BYTES = 65536

async function readBoundedResponseBuffer(response, maxBytes) {
  if (!response?.body) throw failure('artifact_download_unavailable', 502)
  const declared = Number(response.headers?.get?.('content-length'))
  if (Number.isFinite(declared) && declared > maxBytes) {
    throw failure('artifact_integrity_failed', 502)
  }
  const chunks = []
  let total = 0
  for await (const chunk of response.body) {
    const buf = Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk)
    total += buf.length
    if (total > maxBytes) throw failure('artifact_integrity_failed', 502)
    chunks.push(buf)
  }
  if (total < 1) throw failure('artifact_integrity_failed', 502)
  return Buffer.concat(chunks, total)
}

function writeOctal(target, offset, length, value) {
  const digits = Math.max(0, Math.floor(value)).toString(8)
  const padded = digits.padStart(length - 1, '0').slice(-(length - 1))
  target.write(padded, offset, length - 1, 'ascii')
  target[offset + length - 1] = 0
}

function buildUstarTar(entries) {
  const blocks = []
  const nowSec = Math.floor(Date.now() / 1000)
  for (const entry of entries) {
    const nameBuf = Buffer.from(entry.name, 'utf8')
    if (nameBuf.length === 0 || nameBuf.length > 100 || entry.name.startsWith('/') || entry.name.includes('..')) {
      throw failure('artifact_package_invalid', 500)
    }
    const content = Buffer.isBuffer(entry.content) ? entry.content : Buffer.from(entry.content, 'utf8')
    const header = Buffer.alloc(512, 0)
    nameBuf.copy(header, 0)
    writeOctal(header, 100, 8, entry.mode ?? 0o644)
    writeOctal(header, 108, 8, 0)
    writeOctal(header, 116, 8, 0)
    writeOctal(header, 124, 12, content.length)
    writeOctal(header, 136, 12, entry.mtime ?? nowSec)
    header.fill(0x20, 148, 156)
    header[156] = 0x30 // '0' regular file
    header.write('ustar\0', 257, 6, 'ascii')
    header.write('00', 263, 2, 'ascii')
    header.write('root', 265, 4, 'ascii')
    header.write('root', 297, 4, 'ascii')
    let sum = 0
    for (let i = 0; i < 512; i++) sum += header[i]
    const chk = sum.toString(8).padStart(6, '0')
    header.write(chk, 148, 6, 'ascii')
    header[154] = 0
    header[155] = 0x20
    blocks.push(header)
    if (content.length > 0) {
      blocks.push(content)
      const rem = content.length % 512
      if (rem !== 0) blocks.push(Buffer.alloc(512 - rem, 0))
    }
  }
  blocks.push(Buffer.alloc(1024, 0))
  return Buffer.concat(blocks)
}

function buildCragGeminiInstallScript({ tag, version }) {
  return `#!/usr/bin/env bash
set -euo pipefail

# CRAGGemini 一键离线/本地安装脚本
# 版本: v${version} (${tag})
# 用法: sudo bash install.sh [--dir /opt/vm2api]

INSTALL_DIR="/opt/vm2api"
while [[ $# -gt 0 ]]; do
  case "$1" in
    --dir)
      INSTALL_DIR="\${2:?缺少 --dir 参数}"
      shift 2
      ;;
    -h|--help)
      echo "用法: sudo bash install.sh [--dir /opt/vm2api]"
      exit 0
      ;;
    *)
      echo "未知参数: $1" >&2
      exit 1
      ;;
  esac
done

if [[ "$(uname -s)" != "Linux" ]] || [[ "$(uname -m)" != "x86_64" && "$(uname -m)" != "amd64" ]]; then
  echo "错误: CRAGGemini 仅支持 Linux amd64 (x86_64) 宿主机。" >&2
  exit 1
fi

if [[ "\${EUID:-$(id -u)}" -ne 0 ]]; then
  echo "错误: 请使用 root 或 sudo 运行此安装脚本（sudo bash install.sh）。" >&2
  exit 1
fi

SCRIPT_DIR="$(cd "$(dirname "\${BASH_SOURCE[0]}")" && pwd)"
for f in craggemini craggemini.payload.enc libagy_bridge.so crag-license-public.pem manifest.json; do
  if [[ ! -f "$SCRIPT_DIR/$f" ]]; then
    echo "错误: 安装包缺少必要文件 $f" >&2
    exit 1
  fi
done

echo "[1/3] 校验 CRAGGemini v${version} 签名清单摘要..."
if command -v python3 >/dev/null 2>&1; then
  python3 - "$SCRIPT_DIR" << 'PY'
import hashlib, json, pathlib, sys
root = pathlib.Path(sys.argv[1])
manifest = json.loads((root / "manifest.json").read_text("utf-8"))
expected = manifest.get("sha256") or {}
for name in ("craggemini", "craggemini.payload.enc", "libagy_bridge.so"):
    want = expected.get(name)
    if not want:
        raise SystemExit(f"manifest.json 缺少 {name} 摘要")
    got = hashlib.sha256((root / name).read_bytes()).hexdigest()
    if got != want:
        raise SystemExit(f"{name} SHA-256 校验失败: got={got} want={want}")
print("SHA-256 校验通过")
PY
fi

echo "[2/3] 安装文件到 $INSTALL_DIR/share/gemini/current ..."
TARGET="$INSTALL_DIR/share/gemini/current"
STAGE="$INSTALL_DIR/share/gemini/.staging-v${version}-$$"
mkdir -p "$STAGE"
trap 'rm -rf "$STAGE"' EXIT

install -m 0755 -o root -g root "$SCRIPT_DIR/craggemini" "$STAGE/craggemini"
install -m 0755 -o root -g root "$SCRIPT_DIR/libagy_bridge.so" "$STAGE/libagy_bridge.so"
install -m 0644 -o root -g root "$SCRIPT_DIR/craggemini.payload.enc" "$STAGE/craggemini.payload.enc"
install -m 0644 -o root -g root "$SCRIPT_DIR/crag-license-public.pem" "$STAGE/crag-license-public.pem"
install -m 0644 -o root -g root "$SCRIPT_DIR/manifest.json" "$STAGE/manifest.json"

if [[ -f "$TARGET/agy" ]]; then
  cp -a "$TARGET/agy" "$STAGE/agy"
fi

if [[ -d "$TARGET" ]]; then
  BACKUP="$INSTALL_DIR/share/gemini/previous.$(date -u +%Y%m%dT%H%M%SZ)"
  mv "$TARGET" "$BACKUP"
fi
mv "$STAGE" "$TARGET"
trap - EXIT

echo "[3/3] 检查并重启宿主机服务..."
if command -v systemctl >/dev/null 2>&1 && systemctl list-unit-files vm2api-gemini.service >/dev/null 2>&1; then
  systemctl restart vm2api-gemini.service
  echo "完成: CRAGGemini v${version} 已安装并重启 vm2api-gemini.service。"
else
  echo "完成: CRAGGemini v${version} 已安装到 $TARGET。"
  echo "提示: 若宿主机尚未初始化 Gemini 服务，请运行:"
  echo "  sudo bash $INSTALL_DIR/deploy/install.sh prepare-gemini --dir $INSTALL_DIR"
fi
`
}

export async function buildPurchasedCragGeminiPackage(
  projectRoot,
  { tag },
  { subscription, fetchImpl = globalThis.fetch, broker = null, brokerUrl = null } = {},
) {
  const match = GEMINI_TAG_RE.exec(String(tag || ''))
  if (!match) throw failure('artifact_request_invalid', 400)
  const version = match[1]
  const activeBroker =
    broker || (await getPurchasedArtifactBroker(projectRoot, 'craggemini', { subscription, fetchImpl, brokerUrl }))

  const buffers = {}
  await Promise.all(
    CRAGGEMINI_REQUIRED_ASSETS.map(async (asset) => {
      const { response } = await openPurchasedArtifactStream(
        projectRoot,
        { product: 'craggemini', tag, asset },
        { broker: activeBroker, fetchImpl },
      )
      const maxBytes =
        asset === 'manifest.json' || asset === 'crag-license-public.pem'
          ? MAX_SMALL_ASSET_BYTES
          : MAX_PACKAGE_MEMBER_BYTES
      buffers[asset] = await readBoundedResponseBuffer(response, maxBytes)
    }),
  )

  let manifest
  try {
    manifest = JSON.parse(buffers['manifest.json'].toString('utf8'))
  } catch {
    throw failure('artifact_integrity_failed', 502)
  }
  const expectedHashes = manifest?.sha256
  if (!expectedHashes || typeof expectedHashes !== 'object') {
    throw failure('artifact_integrity_failed', 502)
  }
  for (const name of ['craggemini', 'craggemini.payload.enc', 'libagy_bridge.so']) {
    const want = expectedHashes[name]
    if (typeof want !== 'string' || !HEX64_RE.test(want)) {
      throw failure('artifact_integrity_failed', 502)
    }
    const got = crypto.createHash('sha256').update(buffers[name]).digest('hex')
    if (got !== want) {
      throw failure('artifact_integrity_failed', 502)
    }
  }
  // Verify public key matches our pinned Gemini trust root in deploy/payload.json.
  const pinnedKey = readArtifactIssuer(projectRoot, 'craggemini')
  try {
    const downloadedKey = crypto.createPublicKey(buffers['crag-license-public.pem'].toString('utf8'))
    if (
      downloadedKey.asymmetricKeyType !== 'ed25519' ||
      downloadedKey.export({ format: 'jwk' }).x !== pinnedKey.export({ format: 'jwk' }).x
    ) {
      throw failure('artifact_integrity_failed', 502)
    }
  } catch (err) {
    if (err?.code === 'artifact_integrity_failed') throw err
    throw failure('artifact_integrity_failed', 502)
  }

  const rootDir = `craggemini-${version}-linux-amd64`
  const tarBuffer = buildUstarTar([
    { name: `${rootDir}/craggemini`, content: buffers.craggemini, mode: 0o755 },
    { name: `${rootDir}/craggemini.payload.enc`, content: buffers['craggemini.payload.enc'], mode: 0o644 },
    { name: `${rootDir}/libagy_bridge.so`, content: buffers['libagy_bridge.so'], mode: 0o755 },
    { name: `${rootDir}/crag-license-public.pem`, content: buffers['crag-license-public.pem'], mode: 0o644 },
    { name: `${rootDir}/manifest.json`, content: buffers['manifest.json'], mode: 0o644 },
    {
      name: `${rootDir}/install.sh`,
      content: Buffer.from(buildCragGeminiInstallScript({ tag, version }), 'utf8'),
      mode: 0o755,
    },
  ])
  const buffer = zlib.gzipSync(tarBuffer, { level: 6 })
  const sha256 = crypto.createHash('sha256').update(buffer).digest('hex')
  return {
    product: 'craggemini',
    arch: 'linux-amd64',
    tag,
    version,
    filename: `${rootDir}.tar.gz`,
    size: buffer.length,
    sha256,
    buffer,
  }
}
