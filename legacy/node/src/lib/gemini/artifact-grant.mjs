import crypto from 'node:crypto'

export function localCragArch({
  arch = process.arch,
  platform = process.platform,
  dockerDefaultPlatform = process.env.DOCKER_DEFAULT_PLATFORM,
} = {}) {
  if (platform === 'linux' && ['arm64', 'aarch64'].includes(arch)) return 'arm64'
  const target = String(dockerDefaultPlatform || '')
    .trim()
    .toLowerCase()
  if (/^(?:linux\/)?(?:arm64|aarch64)(?:\/|$)/.test(target)) return 'arm64'
  return 'amd64'
}

export const nativeCragArch = localCragArch()
export const cragArchive = (arch = nativeCragArch) => `crag-v2-licensed-${arch}.tar.gz`
export const artifactArch = (product) => (product === 'crag' ? `linux-${nativeCragArch}` : 'linux-amd64')

// Older descriptors pin the common issuer under amd64 only.
export function cragIssuerPin(descriptor, arch = nativeCragArch) {
  if (!Array.isArray(descriptor?.files)) return undefined
  const pins = descriptor.files.filter((file) => file?.path === `share/crag/kernels/v2/${arch}/crag-license-public.pem`)
  if (!pins.length && arch === 'arm64') return cragIssuerPin(descriptor, 'amd64')
  return pins.length === 1 ? pins[0].sha256 : undefined
}

export const DEFAULT_ARTIFACT_BROKER_URL = 'https://dl.vm2api.org'

export function isAllowedBrokerOrigin(url) {
  if (typeof url !== 'string') return false
  const clean = url.trim().replace(/\/+$/, '')
  return clean === DEFAULT_ARTIFACT_BROKER_URL || /^http:\/\/127\.0\.0\.1:[1-9][0-9]{0,4}$/.test(clean)
}

export function resolveArtifactBrokerOrigin(override = null) {
  const candidate = (override || process.env.VM2API_ARTIFACT_BROKER_URL || DEFAULT_ARTIFACT_BROKER_URL)
    .trim()
    .replace(/\/+$/, '')
  if (!isAllowedBrokerOrigin(candidate)) {
    throw Object.assign(new Error('Invalid artifact broker URL'), {
      code: 'artifact_broker_url_invalid',
      status: 500,
    })
  }
  return candidate
}

const fail = () => {
  throw Object.assign(new Error('Invalid artifact download grant'), { code: 'artifact_grant_invalid', status: 502 })
}

const decode = (value) => {
  if (typeof value !== 'string' || !/^[A-Za-z0-9_-]+$/.test(value)) fail()
  const bytes = Buffer.from(value, 'base64url')
  if (bytes.toString('base64url') !== value) fail()
  return bytes
}

export function validateArtifactGrantResponse(
  data,
  {
    product,
    arch = artifactArch(product),
    hostId,
    publicKeyPem,
    publicKey,
    expectedBrokerUrl = resolveArtifactBrokerOrigin(),
    nowSec = Math.floor(Date.now() / 1000),
  } = {},
) {
  if (
    !data ||
    typeof data.grant !== 'string' ||
    data.grant.length > 2048 ||
    !['crag', 'craggemini'].includes(product) ||
    !/^[a-f0-9]{64}$/.test(hostId || '') ||
    !isAllowedBrokerOrigin(expectedBrokerUrl) ||
    data.broker_url !== expectedBrokerUrl
  )
    fail()
  const parts = data.grant.split('.')
  if (parts.length !== 3 || parts[0] !== 'CRAGD1') fail()
  const raw = decode(parts[1])
  const sig = decode(parts[2])
  let claims
  let key
  try {
    claims = JSON.parse(new TextDecoder('utf-8', { fatal: true }).decode(raw))
    key = publicKey?.type === 'public' ? publicKey : crypto.createPublicKey(publicKeyPem || publicKey)
  } catch {
    fail()
  }
  if (
    sig.length !== 64 ||
    key.asymmetricKeyType !== 'ed25519' ||
    !crypto.verify(null, Buffer.concat([Buffer.from('CRAGD1\0'), raw]), key, sig)
  )
    fail()
  if (
    !claims ||
    Object.keys(claims).sort().join(',') !== 'arch,channels,exp,host_id,iat,jti,product,v' ||
    claims.v !== 1 ||
    claims.product !== product ||
    claims.host_id !== hostId ||
    claims.arch !== arch ||
    (arch !== 'linux-amd64' && !(product === 'crag' && arch === 'linux-arm64')) ||
    typeof claims.jti !== 'string' ||
    !/^[A-Za-z0-9_-]{8,64}$/.test(claims.jti) ||
    !Number.isSafeInteger(claims.iat) ||
    !Number.isSafeInteger(claims.exp) ||
    claims.iat < 0 ||
    claims.iat > nowSec + 30 ||
    claims.exp <= nowSec ||
    claims.exp <= claims.iat ||
    claims.exp - claims.iat > 900 ||
    !Array.isArray(claims.channels) ||
    claims.channels.length !== 1 ||
    claims.channels[0] !== 'stable' ||
    data.product !== product ||
    data.arch !== claims.arch ||
    data.jti !== claims.jti ||
    data.issued_at !== claims.iat ||
    data.expires_at !== claims.exp
  )
    fail()
  return { ...data, claims }
}
