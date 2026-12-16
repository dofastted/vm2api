/**
 * SSRF-safe async remote image URL materializer for Gemini / Antigravity inbound paths (SSOT).
 *
 * Aligns with Rust `scheduler/crates/gateway-upstream/src/media_materialize.rs`:
 * - Only `http:` / `https:` schemes without embedded `user:pass@` credentials.
 * - Explicit DNS lookup (`{ all: true }`) checking EVERY returned IPv4/IPv6 address
 *   (including IPv4-mapped/compatible IPv6, NAT64, 6to4, loopback, RFC1918, link-local /
 *   cloud metadata `169.254.0.0/16`, CGNAT `100.64.0.0/10`, ULA `fc00::/7`, unspecified,
 *   multicast, documentation, and reserved ranges).
 * - Pins the validated IP directly on the outbound `http`/`https` socket (preserving `Host`
 *   and TLS SNI `servername`) to prevent DNS rebinding.
 * - Disables automatic redirects and manually follows at most 3 hops, re-running full
 *   URL + DNS + IP SSRF validation on every hop.
 * - Enforces total timeout (10s), streaming byte ceiling (20 MiB), allowlisted 4-MIME
 *   header + magic-byte verification, and pixel dimension cap (8000px via `images.mjs`).
 * - Copy-on-write across `anthropic`, `openai-chat`, `openai-responses`, `gemini`, and
 *   `openai-images`; never silently downgrades a failed image URL to text.
 */

import dns from 'node:dns'
import http from 'node:http'
import https from 'node:https'
import net from 'node:net'
import { canonicalizeInlineBase64, normalizeGeminiMediaMime, parseInlineDataUrl } from './gemini-model-policy.mjs'
import { MAX_IMAGE_DIMENSION, parseImageDimensions } from './images.mjs'

export const DEFAULT_MAX_REMOTE_IMAGE_BYTES = 20 * 1024 * 1024
export const DEFAULT_MAX_REMOTE_IMAGE_DIMENSION = MAX_IMAGE_DIMENSION
export const DEFAULT_REMOTE_IMAGE_TIMEOUT_MS = 10_000
export const DEFAULT_MAX_REMOTE_IMAGE_REDIRECTS = 3

const ALLOWED_REMOTE_IMAGE_MIMES = new Set(['image/png', 'image/jpeg', 'image/webp', 'image/gif'])
const REDIRECT_STATUSES = new Set([301, 302, 303, 307, 308])
const PNG_MAGIC = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a])
const OCTET_STREAM_MIMES = new Set(['application/octet-stream', 'binary/octet-stream'])

function isPlainObject(v) {
  return Boolean(v) && typeof v === 'object' && !Array.isArray(v)
}

function makeMediaError(message, reason, extraDetails = null) {
  const err = new Error(message)
  err.status = 400
  err.code = 'gemini_invalid_request'
  err.localError = true
  err.retryable = false
  err.failoverable = false
  err.tripCircuit = false
  err.details = extraDetails ? { reason, ...extraDetails } : { reason }
  return err
}

function parseIpv4Octets(ip) {
  const parts = ip.split('.')
  if (parts.length !== 4) return null
  const out = new Array(4)
  for (let i = 0; i < 4; i += 1) {
    if (!/^\d{1,3}$/.test(parts[i])) return null
    const n = Number(parts[i])
    if (!Number.isInteger(n) || n < 0 || n > 255) return null
    out[i] = n
  }
  return out
}

function isDisallowedIpv4Octets(oct) {
  const [a, b, c] = oct
  return (
    a === 0 || // 0.0.0.0/8 (unspecified / "this network")
    a === 10 || // 10.0.0.0/8 (RFC1918)
    (a === 100 && (b & 0xc0) === 64) || // 100.64.0.0/10 (CGNAT RFC6598)
    a === 127 || // 127.0.0.0/8 (loopback)
    (a === 169 && b === 254) || // 169.254.0.0/16 (link-local / cloud metadata)
    (a === 172 && b >= 16 && b <= 31) || // 172.16.0.0/12 (RFC1918)
    (a === 192 && b === 0 && c === 0) || // 192.0.0.0/24 (IETF protocol assignments)
    (a === 192 && b === 0 && c === 2) || // 192.0.2.0/24 (TEST-NET-1)
    (a === 192 && b === 168) || // 192.168.0.0/16 (RFC1918)
    (a === 198 && (b === 18 || b === 19)) || // 198.18.0.0/15 (benchmarking)
    (a === 198 && b === 51 && c === 100) || // 198.51.100.0/24 (TEST-NET-2)
    (a === 203 && b === 0 && c === 113) || // 203.0.113.0/24 (TEST-NET-3)
    a >= 224 // 224.0.0.0/4 multicast + 240.0.0.0/4 reserved + 255.255.255.255 broadcast
  )
}

function parseIpv6Segments(raw) {
  if (!raw || raw.includes('%')) return null
  let str = raw.toLowerCase()
  const lastColon = str.lastIndexOf(':')
  if (lastColon >= 0 && str.slice(lastColon + 1).includes('.')) {
    const v4 = parseIpv4Octets(str.slice(lastColon + 1))
    if (!v4) return null
    const hi = ((v4[0] << 8) | v4[1]).toString(16)
    const lo = ((v4[2] << 8) | v4[3]).toString(16)
    str = `${str.slice(0, lastColon + 1)}${hi}:${lo}`
  }
  const halves = str.split('::')
  if (halves.length > 2) return null
  const parsePart = (part) => {
    if (!part) return []
    const tokens = part.split(':')
    const nums = new Array(tokens.length)
    for (let i = 0; i < tokens.length; i += 1) {
      if (!/^[0-9a-f]{1,4}$/.test(tokens[i])) return null
      nums[i] = Number.parseInt(tokens[i], 16)
    }
    return nums
  }
  const left = parsePart(halves[0])
  if (!left) return null
  if (halves.length === 1) {
    return left.length === 8 ? left : null
  }
  const right = parsePart(halves[1])
  if (!right) return null
  const missing = 8 - left.length - right.length
  if (missing < 1) return null
  return [...left, ...new Array(missing).fill(0), ...right]
}

function embeddedIpv4Octets(hi, lo) {
  return [(hi >> 8) & 0xff, hi & 0xff, (lo >> 8) & 0xff, lo & 0xff]
}

function isDisallowedIpv6Segments(segs) {
  const leadZero5 = segs[0] === 0 && segs[1] === 0 && segs[2] === 0 && segs[3] === 0 && segs[4] === 0
  // ::ffff:0:0/96 (IPv4-mapped IPv6)
  if (leadZero5 && segs[5] === 0xffff) {
    return isDisallowedIpv4Octets(embeddedIpv4Octets(segs[6], segs[7]))
  }
  // ::/96 (unspecified ::, loopback ::1, and deprecated IPv4-compatible addresses)
  if (leadZero5 && segs[5] === 0) {
    if (segs[6] === 0 && (segs[7] === 0 || segs[7] === 1)) return true
    return isDisallowedIpv4Octets(embeddedIpv4Octets(segs[6], segs[7]))
  }
  // 64:ff9b::/96 (NAT64 well-known prefix)
  if (segs[0] === 0x0064 && segs[1] === 0xff9b && segs[2] === 0 && segs[3] === 0 && segs[4] === 0 && segs[5] === 0) {
    return isDisallowedIpv4Octets(embeddedIpv4Octets(segs[6], segs[7]))
  }
  // 64:ff9b:1::/48 (NAT64 local-use prefix)
  if (segs[0] === 0x0064 && segs[1] === 0xff9b && segs[2] === 0x0001) return true
  // 2002::/16 (6to4 embedding IPv4 in segments 1..2)
  if (segs[0] === 0x2002) {
    return isDisallowedIpv4Octets(embeddedIpv4Octets(segs[1], segs[2]))
  }
  return (
    (segs[0] & 0xff00) === 0xff00 || // ff00::/8 multicast
    (segs[0] & 0xfe00) === 0xfc00 || // fc00::/7 ULA
    (segs[0] & 0xffc0) === 0xfe80 || // fe80::/10 link-local
    (segs[0] & 0xffc0) === 0xfec0 || // fec0::/10 deprecated site-local
    (segs[0] === 0x2001 && segs[1] === 0x0db8) // 2001:db8::/32 documentation
  )
}

/** Fail-closed SSRF IP check: returns `true` for any non-public or unparseable IP string. */
export function isDisallowedRemoteIp(rawIp) {
  if (typeof rawIp !== 'string') return true
  const cleaned = rawIp.trim().replace(/^\[|\]$/g, '')
  if (!cleaned || cleaned.includes('%')) return true
  const version = net.isIP(cleaned)
  if (version === 4) {
    const oct = parseIpv4Octets(cleaned)
    return !oct || isDisallowedIpv4Octets(oct)
  }
  if (version === 6) {
    const segs = parseIpv6Segments(cleaned)
    return !segs || isDisallowedIpv6Segments(segs)
  }
  return true
}

function isDisallowedHostname(cleanHost) {
  return (
    !cleanHost ||
    cleanHost === 'localhost' ||
    cleanHost.endsWith('.localhost') ||
    cleanHost.endsWith('.local') ||
    cleanHost.endsWith('.internal') ||
    cleanHost === 'metadata.goog' ||
    cleanHost.endsWith('.home.arpa')
  )
}

/** Detect allowlisted inline image MIME strictly from file-header magic bytes. */
export function detectImageMimeFromMagic(buf) {
  if (!buf || buf.length < 4) return null
  if (buf.length >= 24 && buf.subarray(0, 8).equals(PNG_MAGIC)) return 'image/png'
  if (buf[0] === 0xff && buf[1] === 0xd8 && buf[2] === 0xff) return 'image/jpeg'
  if (buf.length >= 10) {
    const gifHdr = buf.subarray(0, 6).toString('latin1')
    if (gifHdr === 'GIF87a' || gifHdr === 'GIF89a') return 'image/gif'
  }
  if (
    buf.length >= 25 &&
    buf.subarray(0, 4).toString('latin1') === 'RIFF' &&
    buf.subarray(8, 12).toString('latin1') === 'WEBP'
  ) {
    return 'image/webp'
  }
  return null
}

/**
 * Validate remote image URL against SSRF policy and resolve all DNS answers.
 * Returns the pinned IP/family to bind directly to the outbound socket.
 */
export async function validateAndResolveRemoteImageUrl(
  rawUrl,
  { lookup = dns.promises.lookup, blockPrivateIps = true } = {},
) {
  const trimmed = typeof rawUrl === 'string' ? rawUrl.trim() : ''
  if (!trimmed) {
    throw makeMediaError('Remote image URL must be a non-empty string.', 'invalid_media')
  }
  let parsed
  try {
    parsed = new URL(trimmed)
  } catch {
    throw makeMediaError('Invalid remote image URL.', 'invalid_media')
  }
  if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') {
    throw makeMediaError(
      `Unsupported remote image URL scheme '${parsed.protocol.replace(/:$/, '')}'; only http and https are allowed.`,
      'unsupported_media_type',
    )
  }
  if (parsed.username || parsed.password) {
    throw makeMediaError('Remote image URL must not contain embedded credentials.', 'ssrf_blocked')
  }
  const rawHost = parsed.hostname || ''
  if (rawHost.includes('%')) {
    throw makeMediaError('Remote image URL host contains an unsupported zone identifier.', 'ssrf_blocked')
  }
  const cleanHost = rawHost
    .replace(/^\[|\]$/g, '')
    .replace(/\.+$/, '')
    .toLowerCase()
  if (!cleanHost) {
    throw makeMediaError('Remote image URL is missing a host.', 'invalid_media')
  }
  if (blockPrivateIps && isDisallowedHostname(cleanHost)) {
    throw makeMediaError(`Blocked private/local remote image host '${rawHost}'.`, 'ssrf_blocked')
  }
  const literalVersion = net.isIP(cleanHost)
  if (literalVersion === 4 || literalVersion === 6) {
    if (blockPrivateIps && isDisallowedRemoteIp(cleanHost)) {
      throw makeMediaError(`Blocked non-public IP '${cleanHost}' in remote image URL.`, 'ssrf_blocked')
    }
    return {
      url: parsed,
      pinnedIp: cleanHost,
      family: literalVersion,
      hostHeader: parsed.host,
      servername: undefined,
    }
  }
  let resolved
  try {
    const out = await lookup(cleanHost, { all: true, verbatim: true })
    resolved = Array.isArray(out) ? out : out ? [out] : []
  } catch (err) {
    throw makeMediaError(`Failed to resolve remote image host '${rawHost}': ${err?.message || err}`, 'invalid_media')
  }
  if (!resolved.length) {
    throw makeMediaError(`Remote image host '${rawHost}' resolved to zero addresses.`, 'invalid_media')
  }
  for (const entry of resolved) {
    const ip = typeof entry === 'string' ? entry : entry?.address
    if (!ip || (blockPrivateIps && isDisallowedRemoteIp(ip))) {
      throw makeMediaError(
        `Blocked remote image host '${rawHost}' resolving to non-public IP '${ip || 'unknown'}'.`,
        'ssrf_blocked',
      )
    }
  }
  const first = resolved[0]
  const pinnedIp = typeof first === 'string' ? first : first.address
  const family = (typeof first === 'object' && first?.family) || net.isIP(pinnedIp) || 4
  return {
    url: parsed,
    pinnedIp,
    family,
    hostHeader: parsed.host,
    servername: cleanHost,
  }
}

function singlePinnedHop(target, { maxBytes, remainingMs, signal, requestImpl = null }) {
  const isHttps = target.url.protocol === 'https:'
  const port = target.url.port ? Number(target.url.port) : isHttps ? 443 : 80
  const reqPath = `${target.url.pathname || '/'}${target.url.search || ''}`
  const transportRequest = requestImpl || (isHttps ? https.request : http.request)
  const pinnedLookup = (_hostname, opts, cb) => {
    if (typeof opts === 'function') {
      opts(null, target.pinnedIp, target.family)
      return
    }
    if (opts && opts.all) {
      cb(null, [{ address: target.pinnedIp, family: target.family }])
      return
    }
    cb(null, target.pinnedIp, target.family)
  }

  return new Promise((resolve, reject) => {
    if (signal?.aborted) {
      reject(makeMediaError('Remote image download was cancelled.', 'invalid_media'))
      return
    }
    if (remainingMs <= 0) {
      reject(makeMediaError('Remote image download timed out.', 'invalid_media'))
      return
    }
    let settled = false
    let req = null
    let activeRes = null
    let timer = null
    const cleanup = () => {
      if (timer) {
        clearTimeout(timer)
        timer = null
      }
      if (signal) signal.removeEventListener('abort', onAbort)
    }
    const fail = (err) => {
      if (settled) return
      settled = true
      cleanup()
      if (activeRes && !activeRes.destroyed) activeRes.destroy()
      if (req && !req.destroyed) req.destroy()
      reject(err)
    }
    const succeed = (val) => {
      if (settled) return
      settled = true
      cleanup()
      resolve(val)
    }
    const onAbort = () => fail(makeMediaError('Remote image download was cancelled.', 'invalid_media'))
    if (signal) signal.addEventListener('abort', onAbort, { once: true })
    timer = setTimeout(() => {
      fail(makeMediaError('Remote image download timed out.', 'invalid_media'))
    }, remainingMs)

    const options = {
      protocol: target.url.protocol,
      host: target.pinnedIp,
      hostname: target.pinnedIp,
      family: target.family,
      port,
      method: 'GET',
      path: reqPath,
      agent: false,
      lookup: pinnedLookup,
      headers: {
        Host: target.hostHeader,
        Accept: 'image/png,image/jpeg,image/webp,image/gif;q=0.9,*/*;q=0.1',
        'User-Agent': 'vm2api-image-fetcher/1.0',
        Connection: 'close',
      },
      ...(isHttps && target.servername ? { servername: target.servername } : {}),
    }

    try {
      req = transportRequest(options, (res) => {
        activeRes = res
        const status = res.statusCode || 0
        if (REDIRECT_STATUSES.has(status)) {
          const location = typeof res.headers?.location === 'string' ? res.headers.location.trim() : ''
          succeed({ redirect: true, status, location })
          if (!res.destroyed) res.destroy()
          if (req && !req.destroyed) req.destroy()
          return
        }
        if (status !== 200) {
          res.resume()
          fail(makeMediaError(`Remote image download failed with HTTP ${status}.`, 'invalid_media', { status }))
          return
        }
        const rawCt = typeof res.headers?.['content-type'] === 'string' ? res.headers['content-type'] : ''
        const normCt = rawCt ? normalizeGeminiMediaMime(rawCt) : ''
        if (normCt && !OCTET_STREAM_MIMES.has(normCt) && !ALLOWED_REMOTE_IMAGE_MIMES.has(normCt)) {
          res.resume()
          fail(
            makeMediaError(
              `Unsupported remote image content-type '${normCt}'; only PNG, JPEG, WebP, and GIF images are supported.`,
              'unsupported_media_type',
              { media_type: normCt },
            ),
          )
          return
        }
        const rawLen = res.headers?.['content-length']
        if (rawLen !== undefined) {
          const declaredLen = Number(String(rawLen).trim())
          if (Number.isFinite(declaredLen) && declaredLen > maxBytes) {
            res.resume()
            fail(
              makeMediaError(`Remote image exceeds maximum allowed size of ${maxBytes} bytes.`, 'media_too_large', {
                limit: maxBytes,
                actual: declaredLen,
              }),
            )
            return
          }
        }
        const chunks = []
        let total = 0
        res.on('data', (chunk) => {
          const buf = Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk)
          total += buf.length
          if (total > maxBytes) {
            fail(
              makeMediaError(`Remote image exceeds maximum allowed size of ${maxBytes} bytes.`, 'media_too_large', {
                limit: maxBytes,
              }),
            )
            return
          }
          chunks.push(buf)
        })
        res.on('end', () => {
          if (settled) return
          succeed({ redirect: false, status, contentType: normCt, buffer: Buffer.concat(chunks, total) })
        })
        res.on('error', (err) => {
          fail(makeMediaError(`Remote image stream error: ${err?.message || err}`, 'invalid_media'))
        })
      })
    } catch (err) {
      fail(makeMediaError(`Remote image request failed: ${err?.message || err}`, 'invalid_media'))
      return
    }
    req.on('error', (err) => {
      fail(makeMediaError(`Remote image request error: ${err?.message || err}`, 'invalid_media'))
    })
    req.end()
  })
}

/**
 * Fetch a remote HTTP(S) image URL with SSRF protection, IP pinning, manual redirect
 * re-validation, byte limit, magic-byte sniffing, and pixel dimension validation.
 */
export async function fetchRemoteImageAsBase64(
  rawUrl,
  {
    maxBytes = DEFAULT_MAX_REMOTE_IMAGE_BYTES,
    maxDimension = DEFAULT_MAX_REMOTE_IMAGE_DIMENSION,
    timeoutMs = DEFAULT_REMOTE_IMAGE_TIMEOUT_MS,
    maxRedirects = DEFAULT_MAX_REMOTE_IMAGE_REDIRECTS,
    blockPrivateIps = true,
    lookup = dns.promises.lookup,
    requestImpl = null,
    signal = null,
  } = {},
) {
  const deadline = Date.now() + timeoutMs
  let currentUrl = typeof rawUrl === 'string' ? rawUrl.trim() : ''

  for (let hop = 0; hop <= maxRedirects; hop += 1) {
    const target = await validateAndResolveRemoteImageUrl(currentUrl, { lookup, blockPrivateIps })
    const remainingMs = deadline - Date.now()
    const outcome = await singlePinnedHop(target, { maxBytes, remainingMs, signal, requestImpl })
    if (outcome.redirect) {
      if (!outcome.location) {
        throw makeMediaError('Remote image redirect is missing a Location header.', 'invalid_media')
      }
      if (hop >= maxRedirects) {
        throw makeMediaError(`Remote image exceeded maximum redirect hops (${maxRedirects}).`, 'too_many_redirects', {
          max_redirects: maxRedirects,
        })
      }
      try {
        currentUrl = new URL(outcome.location, target.url).toString()
      } catch {
        throw makeMediaError('Remote image redirect Location URL is invalid.', 'invalid_media')
      }
      continue
    }

    const buf = outcome.buffer
    if (!buf || buf.length === 0) {
      throw makeMediaError('Remote image response body is empty.', 'invalid_media')
    }
    const detectedMime = detectImageMimeFromMagic(buf)
    if (!detectedMime || !ALLOWED_REMOTE_IMAGE_MIMES.has(detectedMime)) {
      throw makeMediaError(
        'Remote image bytes do not match PNG, JPEG, WebP, or GIF magic headers.',
        'unsupported_media_type',
      )
    }
    const dims = parseImageDimensions(buf)
    if (!dims || dims.width <= 0 || dims.height <= 0) {
      throw makeMediaError('Unable to parse valid image dimensions from remote image.', 'invalid_media')
    }
    if (maxDimension > 0 && (dims.width > maxDimension || dims.height > maxDimension)) {
      throw makeMediaError(
        `Remote image dimensions ${dims.width}x${dims.height} exceed maximum allowed ${maxDimension}px.`,
        'image_too_large',
        { width: dims.width, height: dims.height, max_dimension: maxDimension },
      )
    }
    return {
      mimeType: detectedMime,
      data: buf.toString('base64'),
      bytes: buf.length,
      width: dims.width,
      height: dims.height,
    }
  }

  throw makeMediaError(`Remote image exceeded maximum redirect hops (${maxRedirects}).`, 'too_many_redirects')
}

/** Normalize a `data:` URL string (trim, case-insensitive prefix, strip MIME `;param`, `image/jpg -> image/jpeg`, standard padded base64). */
export function normalizeInlineImageDataUrl(rawUrl, fallbackMime = '') {
  if (typeof rawUrl !== 'string') return rawUrl
  const trimmed = rawUrl.trim()
  if (!/^data:/i.test(trimmed)) return rawUrl
  const parsed = parseInlineDataUrl(trimmed)
  if (!parsed) return rawUrl
  const mime =
    parsed.mimeType && parsed.mimeType !== 'application/octet-stream'
      ? parsed.mimeType
      : normalizeGeminiMediaMime(fallbackMime) || 'application/octet-stream'
  const next = `data:${mime};base64,${parsed.data}`
  return next === rawUrl ? rawUrl : next
}

/** Normalize an Anthropic `{ type: 'image', source }` block (`url: "data:..."` -> `base64`, clean MIME/base64). Copy-on-write. */
export function normalizeAnthropicImageBlock(blk) {
  if (!isPlainObject(blk) || blk.type !== 'image') return blk
  if (isPlainObject(blk.source)) {
    const src = blk.source
    if (src.type === 'url' && typeof src.url === 'string' && /^\s*data:/i.test(src.url)) {
      const parsed = parseInlineDataUrl(src.url)
      if (!parsed) return blk
      const mediaType =
        parsed.mimeType && parsed.mimeType !== 'application/octet-stream'
          ? parsed.mimeType
          : normalizeGeminiMediaMime(src.media_type) || 'image/png'
      return {
        ...blk,
        source: {
          type: 'base64',
          media_type: mediaType,
          data: parsed.data,
        },
      }
    }
    if (src.type === 'base64' && typeof src.data === 'string') {
      const nextMime = src.media_type != null ? normalizeGeminiMediaMime(src.media_type) : src.media_type
      const canonical = canonicalizeInlineBase64(src.data)
      const nextData = canonical ?? src.data
      if (nextMime !== src.media_type || nextData !== src.data) {
        return { ...blk, source: { ...src, media_type: nextMime, data: nextData } }
      }
    }
    return blk
  }
  // Flat MCP-style image block inside tool_result: `{ type: 'image', mimeType|mime_type|media_type, data }`
  if (typeof blk.data === 'string') {
    const mimeKey =
      blk.mimeType !== undefined
        ? 'mimeType'
        : blk.media_type !== undefined
          ? 'media_type'
          : blk.mime_type !== undefined
            ? 'mime_type'
            : null
    const nextMime = mimeKey ? normalizeGeminiMediaMime(blk[mimeKey]) : undefined
    const canonical = canonicalizeInlineBase64(blk.data)
    const nextData = canonical ?? blk.data
    if ((mimeKey && nextMime !== blk[mimeKey]) || nextData !== blk.data) {
      return { ...blk, ...(mimeKey ? { [mimeKey]: nextMime } : {}), data: nextData }
    }
  }
  return blk
}

/**
 * Copy-on-write materialization of remote HTTP(S) image URLs into inline base64 across
 * `anthropic`, `openai-chat`, `openai-responses`, `gemini`, and `openai-images`.
 */
export async function materializeGeminiInboundRemoteImages(protocol, body, opts = {}) {
  if (!isPlainObject(body)) return { body, changed: false, count: 0 }
  const fetcher = opts.fetchRemoteImage || ((url) => fetchRemoteImageAsBase64(url, opts))
  const cache = new Map()
  let count = 0

  const resolveRemoteUrl = async (rawUrl) => {
    const trimmed = rawUrl.trim()
    let pending = cache.get(trimmed)
    if (!pending) {
      pending = Promise.resolve(fetcher(trimmed))
      cache.set(trimmed, pending)
    }
    const result = await pending
    count += 1
    return result
  }

  const isRemoteNonDataUrl = (val) => typeof val === 'string' && val.trim().length > 0 && !/^data:/i.test(val.trim())

  const materializeUrlToDataUrl = async (rawUrl) => {
    if (!isRemoteNonDataUrl(rawUrl)) return rawUrl
    const mat = await resolveRemoteUrl(rawUrl)
    return `data:${mat.mimeType};base64,${mat.data}`
  }

  const mapOpenAiImagePart = async (part) => {
    if (!isPlainObject(part)) return part
    if (part.type === 'image_url') {
      if (typeof part.image_url === 'string' && isRemoteNonDataUrl(part.image_url)) {
        return { ...part, image_url: await materializeUrlToDataUrl(part.image_url) }
      }
      if (isPlainObject(part.image_url) && isRemoteNonDataUrl(part.image_url.url)) {
        return { ...part, image_url: { ...part.image_url, url: await materializeUrlToDataUrl(part.image_url.url) } }
      }
      return part
    }
    if (part.type === 'input_image' || part.type === 'output_image') {
      if (typeof part.image_url === 'string' && isRemoteNonDataUrl(part.image_url)) {
        return { ...part, image_url: await materializeUrlToDataUrl(part.image_url) }
      }
      if (isPlainObject(part.image_url) && isRemoteNonDataUrl(part.image_url.url)) {
        return { ...part, image_url: { ...part.image_url, url: await materializeUrlToDataUrl(part.image_url.url) } }
      }
      if (typeof part.url === 'string' && isRemoteNonDataUrl(part.url)) {
        return { ...part, url: await materializeUrlToDataUrl(part.url) }
      }
      return part
    }
    return part
  }

  const mapArrayAsync = async (arr, fn) => {
    let changed = false
    const out = new Array(arr.length)
    for (let i = 0; i < arr.length; i += 1) {
      const next = await fn(arr[i])
      if (next !== arr[i]) changed = true
      out[i] = next
    }
    return changed ? out : arr
  }

  if (protocol === 'anthropic') {
    if (!Array.isArray(body.messages)) return { body, changed: false, count: 0 }
    const mapAnthropicBlock = async (blk) => {
      if (!isPlainObject(blk)) return blk
      if (blk.type === 'image' && isPlainObject(blk.source) && blk.source.type === 'url') {
        if (isRemoteNonDataUrl(blk.source.url)) {
          const mat = await resolveRemoteUrl(blk.source.url)
          return { ...blk, source: { type: 'base64', media_type: mat.mimeType, data: mat.data } }
        }
        return blk
      }
      if (
        blk.type === 'document' &&
        isPlainObject(blk.source) &&
        blk.source.type === 'content' &&
        Array.isArray(blk.source.content)
      ) {
        const nextSub = await mapArrayAsync(blk.source.content, mapAnthropicBlock)
        return nextSub !== blk.source.content ? { ...blk, source: { ...blk.source, content: nextSub } } : blk
      }
      if (blk.type === 'tool_result') {
        if (Array.isArray(blk.content)) {
          const nextSub = await mapArrayAsync(blk.content, mapAnthropicBlock)
          return nextSub !== blk.content ? { ...blk, content: nextSub } : blk
        }
        if (isPlainObject(blk.content)) {
          const nextObj = await mapAnthropicBlock(blk.content)
          return nextObj !== blk.content ? { ...blk, content: nextObj } : blk
        }
      }
      return blk
    }
    const nextMessages = await mapArrayAsync(body.messages, async (msg) => {
      if (!isPlainObject(msg) || !Array.isArray(msg.content)) return msg
      const nextContent = await mapArrayAsync(msg.content, mapAnthropicBlock)
      return nextContent !== msg.content ? { ...msg, content: nextContent } : msg
    })
    return nextMessages !== body.messages
      ? { body: { ...body, messages: nextMessages }, changed: true, count }
      : { body, changed: false, count: 0 }
  }

  if (protocol === 'openai-chat') {
    if (!Array.isArray(body.messages)) return { body, changed: false, count: 0 }
    const nextMessages = await mapArrayAsync(body.messages, async (msg) => {
      if (!isPlainObject(msg) || !Array.isArray(msg.content)) return msg
      const nextContent = await mapArrayAsync(msg.content, mapOpenAiImagePart)
      return nextContent !== msg.content ? { ...msg, content: nextContent } : msg
    })
    return nextMessages !== body.messages
      ? { body: { ...body, messages: nextMessages }, changed: true, count }
      : { body, changed: false, count: 0 }
  }

  if (protocol === 'openai-responses') {
    if (!Array.isArray(body.input)) return { body, changed: false, count: 0 }
    const nextInput = await mapArrayAsync(body.input, async (item) => {
      if (!isPlainObject(item)) return item
      if (item.type === 'input_image' || item.type === 'output_image' || item.type === 'image_url') {
        return mapOpenAiImagePart(item)
      }
      let nextItem = item
      if (Array.isArray(item.content)) {
        const nextContent = await mapArrayAsync(item.content, mapOpenAiImagePart)
        if (nextContent !== item.content) nextItem = { ...nextItem, content: nextContent }
      }
      if (Array.isArray(item.output)) {
        const nextOutput = await mapArrayAsync(item.output, mapOpenAiImagePart)
        if (nextOutput !== item.output) nextItem = { ...nextItem, output: nextOutput }
      } else if (isPlainObject(item.output)) {
        const nextOutput = await mapOpenAiImagePart(item.output)
        if (nextOutput !== item.output) nextItem = { ...nextItem, output: nextOutput }
      }
      return nextItem
    })
    return nextInput !== body.input
      ? { body: { ...body, input: nextInput }, changed: true, count }
      : { body, changed: false, count: 0 }
  }

  if (protocol === 'gemini') {
    if (!Array.isArray(body.contents)) return { body, changed: false, count: 0 }
    const mapGeminiPart = async (part) => {
      if (!isPlainObject(part)) return part
      const fd = isPlainObject(part.fileData) ? part.fileData : isPlainObject(part.file_data) ? part.file_data : null
      if (fd) {
        const uri = typeof fd.fileUri === 'string' ? fd.fileUri : typeof fd.file_uri === 'string' ? fd.file_uri : ''
        if (/^\s*https?:/i.test(uri)) {
          const mat = await resolveRemoteUrl(uri)
          const rest = { ...part }
          delete rest.fileData
          delete rest.file_data
          return { ...rest, inlineData: { mimeType: mat.mimeType, data: mat.data } }
        }
      }
      const frKey = isPlainObject(part.functionResponse)
        ? 'functionResponse'
        : isPlainObject(part.function_response)
          ? 'function_response'
          : null
      if (frKey && Array.isArray(part[frKey].parts)) {
        const nextNested = await mapArrayAsync(part[frKey].parts, mapGeminiPart)
        if (nextNested !== part[frKey].parts) {
          return { ...part, [frKey]: { ...part[frKey], parts: nextNested } }
        }
      }
      return part
    }
    const nextContents = await mapArrayAsync(body.contents, async (turn) => {
      if (!isPlainObject(turn) || !Array.isArray(turn.parts)) return turn
      const nextParts = await mapArrayAsync(turn.parts, mapGeminiPart)
      return nextParts !== turn.parts ? { ...turn, parts: nextParts } : turn
    })
    return nextContents !== body.contents
      ? { body: { ...body, contents: nextContents }, changed: true, count }
      : { body, changed: false, count: 0 }
  }

  if (protocol === 'openai-images') {
    const mapImageEntry = async (entry) => {
      if (typeof entry === 'string') {
        const trimmed = entry.trim()
        if (/^data:/i.test(trimmed)) return normalizeInlineImageDataUrl(entry)
        if (/^[a-z][a-z0-9+.-]*:/i.test(trimmed)) return materializeUrlToDataUrl(entry)
        return entry
      }
      if (isPlainObject(entry)) {
        if (typeof entry.image_url === 'string') {
          const next = await mapImageEntry(entry.image_url)
          return next !== entry.image_url ? { ...entry, image_url: next } : entry
        }
        if (typeof entry.url === 'string') {
          const next = await mapImageEntry(entry.url)
          return next !== entry.url ? { ...entry, url: next } : entry
        }
        if (typeof entry.b64_json === 'string') {
          const canonical = canonicalizeInlineBase64(entry.b64_json)
          return canonical && canonical !== entry.b64_json ? { ...entry, b64_json: canonical } : entry
        }
      }
      return entry
    }
    let nextBody = body
    let changed = false
    if (body.image !== undefined) {
      const nextImage = Array.isArray(body.image)
        ? await mapArrayAsync(body.image, mapImageEntry)
        : await mapImageEntry(body.image)
      if (nextImage !== body.image) {
        nextBody = { ...nextBody, image: nextImage }
        changed = true
      }
    }
    if (Array.isArray(body.images)) {
      const nextImages = await mapArrayAsync(body.images, mapImageEntry)
      if (nextImages !== body.images) {
        nextBody = { ...nextBody, images: nextImages }
        changed = true
      }
    }
    if (body.mask !== undefined) {
      const nextMask = await mapImageEntry(body.mask)
      if (nextMask !== body.mask) {
        nextBody = { ...nextBody, mask: nextMask }
        changed = true
      }
    }
    return { body: nextBody, changed, count }
  }

  return { body, changed: false, count: 0 }
}
