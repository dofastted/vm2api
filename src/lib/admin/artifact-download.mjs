import crypto from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'
import { resolveArtifactBrokerOrigin, validateArtifactGrantResponse } from './artifact-grant.mjs'

export const CRAGGEMINI_REQUIRED_ASSETS = Object.freeze([
  'craggemini',
  'craggemini.payload.enc',
  'libagy_bridge.so',
  'crag-license-public.pem',
  'manifest.json',
])

export const CRAG_REQUIRED_ASSETS = Object.freeze(['crag-v2-licensed-amd64.tar.gz'])
export const CRAG_OPTIONAL_ASSETS = Object.freeze(['manifest.json'])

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

export function readArtifactIssuer(projectRoot, product) {
  const spec = specs[product]
  if (!spec) throw failure('artifact_product_invalid', 400)
  try {
    const descriptor = JSON.parse(fs.readFileSync(path.join(projectRoot, 'deploy/payload.json'), 'utf8'))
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
    const cragPinnedFileSha =
      product === 'crag' && Array.isArray(descriptor.files)
        ? descriptor.files.find((f) => f?.path === 'share/crag/kernels/v2/amd64/crag-license-public.pem')?.sha256
        : null
    const pemSha =
      product === 'crag'
        ? descriptor.cragDefaultLinuxAmd64?.issuer_public_key_sha256 || cragPinnedFileSha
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
  { subscription, fetchImpl = globalThis.fetch, brokerUrl = null } = {},
) {
  const spec = specs[product]
  if (!spec) throw failure('artifact_product_invalid', 400)
  if (!subscription) {
    const module = await import(spec.file)
    subscription = module[spec.factory]({ projectRoot, fetchImpl })
  }
  if (typeof subscription?.requestArtifactGrant !== 'function') throw failure(`${spec.prefix}_purchase_required`, 403)
  const issued = await subscription.requestArtifactGrant({ arch: 'linux-amd64', forceRefresh: true })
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
    publicKey: readArtifactIssuer(projectRoot, product),
    expectedBrokerUrl,
  })
  return {
    brokerUrl: validated.broker_url,
    token: validated.grant,
    expiresAt: validated.expires_at,
    jti: validated.jti,
  }
}

function normalizeCatalogRelease(product, row) {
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
    if (!match) return null
    const assets = {}
    for (const name of CRAG_REQUIRED_ASSETS) {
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
    for (const name of CRAG_OPTIONAL_ASSETS) {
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
      version: typeof row.version === 'string' && row.version ? row.version : match[1],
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
  const response = await fetchImpl(
    `${activeBroker.brokerUrl}/v1/catalog?product=${encodeURIComponent(product)}&arch=linux-amd64`,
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
  if (!data || data.ok !== true || !Array.isArray(data.releases)) {
    throw failure('artifact_catalog_invalid', 502)
  }
  const releases = data.releases
    .map((row) => normalizeCatalogRelease(product, row))
    .filter(Boolean)
    .sort((a, b) => compareSemverDesc(a.version, b.version) || b.tag.localeCompare(a.tag))
  return {
    product,
    arch: 'linux-amd64',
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
    body: JSON.stringify({ product, arch: 'linux-amd64', tag, asset, ttl_seconds: ttl, mode: 'worker_signed' }),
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
    arch: 'linux-amd64',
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
    `${activeBroker.brokerUrl}/v1/download/${encodeURIComponent(product)}/linux-amd64/${encodeURIComponent(tag)}/${encodeURIComponent(asset)}`,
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
