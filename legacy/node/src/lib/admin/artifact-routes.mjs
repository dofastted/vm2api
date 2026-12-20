import {
  CRAGGEMINI_REQUIRED_ASSETS,
  CRAG_REQUIRED_ASSETS,
  KERNEL_CRAG_RELEASE_ASSET,
  buildPurchasedCragGeminiPackage,
  createPurchasedArtifactBundleLinks,
  createPurchasedArtifactLink,
  getPurchasedArtifactBroker,
  listPurchasedArtifactReleases,
} from './artifact-download.mjs'
import { isCragPayloadTag, isGeminiPayloadTag } from './release-kernel.mjs'
import { sameOriginPost } from './crag-shop.mjs'

const ROOT = '/api/panel/artifacts'
const products = ['crag', 'craggemini']
const assets = {
  crag: new Set([...CRAG_REQUIRED_ASSETS, 'manifest.json']),
  craggemini: new Set(CRAGGEMINI_REQUIRED_ASSETS),
}

if (CRAG_REQUIRED_ASSETS[0] === 'crag-v2-licensed-amd64.tar.gz') assets.crag.add(KERNEL_CRAG_RELEASE_ASSET)

export function createArtifactDownloadHandler({
  projectRoot,
  subscriptions = {},
  publicBaseUrl,
  json,
  readBody,
  fetchImpl,
  getBroker = getPurchasedArtifactBroker,
  listReleases = listPurchasedArtifactReleases,
  createLink = createPurchasedArtifactLink,
  createBundleLinks = createPurchasedArtifactBundleLinks,
  buildPackage = buildPurchasedCragGeminiPackage,
}) {
  return async (req, res, pathname) => {
    res.setHeader?.('Cache-Control', 'no-store')
    res.setHeader?.('Referrer-Policy', 'no-referrer')
    const failure = (status, code) => json(res, status, { ok: false, error: { code, message: code } })
    const mapError = (error) => {
      const status = [400, 401, 403, 404, 410, 503].includes(error.status) ? error.status : 502
      const code = /^(artifact_[a-z_]+|crag_purchase_required|gemini_purchase_required)$/.test(error.code || '')
        ? error.code
        : 'artifact_download_unavailable'
      return failure(status, code)
    }

    if (req.method === 'GET' && pathname === ROOT) {
      const entries = await Promise.all(
        products.map(async (product) => {
          try {
            await getBroker(projectRoot, product, { subscription: subscriptions[product], fetchImpl })
            return [product, { download_available: true }]
          } catch (error) {
            return [
              product,
              {
                download_available: false,
                code:
                  error.status === 403 || /purchase_required/.test(error.code || '')
                    ? `${product === 'craggemini' ? 'gemini' : 'crag'}_purchase_required`
                    : 'artifact_authority_unavailable',
              },
            ]
          }
        }),
      )
      return json(res, 200, { ok: true, data: { products: Object.fromEntries(entries), crag_asset: CRAG_REQUIRED_ASSETS[0] } })
    }

    if (req.method === 'GET' && pathname === `${ROOT}/catalog`) {
      const url = new URL(req.url || pathname, 'http://localhost')
      const product = url.searchParams.get('product') || 'craggemini'
      if (!products.includes(product)) return failure(400, 'artifact_request_invalid')
      try {
        const data = await listReleases(projectRoot, product, {
          subscription: subscriptions[product],
          fetchImpl,
        })
        return json(res, 200, { ok: true, data })
      } catch (error) {
        return mapError(error)
      }
    }

    if (pathname === `${ROOT}/link` || pathname === `${ROOT}/links`) {
      if (req.method !== 'POST') return failure(405, 'method_not_allowed')
      if (req.apiKeyKind !== 'master' && !sameOriginPost(req, publicBaseUrl))
        return failure(403, 'artifact_origin_required')
      const body = await readBody(req, 4096)
      const isBundle = pathname === `${ROOT}/links`
      const allowedKeys = isBundle ? ['product', 'tag', 'ttl_seconds'] : ['product', 'tag', 'asset', 'ttl_seconds']
      if (
        !body ||
        Array.isArray(body) ||
        typeof body !== 'object' ||
        Object.keys(body).some((key) => !allowedKeys.includes(key)) ||
        !products.includes(body.product) ||
        !(body.product === 'crag' ? isCragPayloadTag(body.tag) : isGeminiPayloadTag(body.tag)) ||
        (!isBundle && body.asset !== undefined && !assets[body.product].has(body.asset)) ||
        (body.ttl_seconds !== undefined &&
          (!Number.isSafeInteger(body.ttl_seconds) || body.ttl_seconds < 1 || body.ttl_seconds > 900))
      ) {
        return failure(400, 'artifact_request_invalid')
      }
      try {
        const data = isBundle
          ? await createBundleLinks(
              projectRoot,
              { product: body.product, tag: body.tag, ttlSeconds: body.ttl_seconds },
              { subscription: subscriptions[body.product], fetchImpl },
            )
          : await createLink(
              projectRoot,
              {
                product: body.product,
                tag: body.tag,
                asset: body.asset || (body.product === 'crag' ? CRAG_REQUIRED_ASSETS[0] : 'craggemini'),
                ttlSeconds: body.ttl_seconds,
              },
              { subscription: subscriptions[body.product], fetchImpl },
            )
        return json(res, 200, { ok: true, data })
      } catch (error) {
        return mapError(error)
      }
    }

    if (pathname === `${ROOT}/package`) {
      if (req.method !== 'POST') return failure(405, 'method_not_allowed')
      if (req.apiKeyKind !== 'master' && !sameOriginPost(req, publicBaseUrl))
        return failure(403, 'artifact_origin_required')
      const body = await readBody(req, 4096)
      if (
        !body ||
        Array.isArray(body) ||
        typeof body !== 'object' ||
        Object.keys(body).some((key) => !['product', 'tag'].includes(key)) ||
        body.product !== 'craggemini' ||
        !isGeminiPayloadTag(body.tag)
      ) {
        return failure(400, 'artifact_request_invalid')
      }
      try {
        const pkg = await buildPackage(
          projectRoot,
          { tag: body.tag },
          { subscription: subscriptions.craggemini, fetchImpl },
        )
        res.writeHead(200, {
          'Content-Type': 'application/gzip',
          'Content-Length': String(pkg.size),
          'Content-Disposition': `attachment; filename="${pkg.filename}"`,
          'X-Content-Type-Options': 'nosniff',
          'Cache-Control': 'no-store',
          'Referrer-Policy': 'no-referrer',
          'X-Artifact-Version': pkg.version,
          'X-Artifact-Tag': pkg.tag,
          'X-Artifact-Sha256': pkg.sha256,
        })
        res.end(pkg.buffer)
        return
      } catch (error) {
        return mapError(error)
      }
    }

    return failure(404, 'not_found')
  }
}
