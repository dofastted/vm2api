import crypto from 'node:crypto'
import fsp from 'node:fs/promises'
import path from 'node:path'
import { promisify } from 'node:util'
import zlib from 'node:zlib'
import { negotiateEncoding } from './respond.mjs'

const gzipAsync = promisify(zlib.gzip)
const brotliCompressAsync = promisify(zlib.brotliCompress)

const MIME = {
  '.css': 'text/css; charset=utf-8',
  '.html': 'text/html; charset=utf-8',
  '.ico': 'image/x-icon',
  '.js': 'text/javascript; charset=utf-8',
  '.json': 'application/json; charset=utf-8',
  '.map': 'application/json; charset=utf-8',
  '.png': 'image/png',
  '.svg': 'image/svg+xml',
  '.txt': 'text/plain; charset=utf-8',
  '.woff': 'font/woff',
  '.woff2': 'font/woff2',
}

const COMPRESSIBLE_EXTS = new Set(['.css', '.html', '.js', '.json', '.map', '.svg', '.txt'])
const BROTLI_MIN_BYTES = 1024
const BROTLI_QUALITY = 4
const SIDECAR_MTIME_SLACK_MS = 1_000
const DEFAULT_MAX_CACHE_BYTES = 64 * 1024 * 1024
const DEFAULT_MAX_CACHE_ENTRIES = 512
const DEFAULT_MAX_SINGLE_ENTRY_BYTES = 16 * 1024 * 1024
const DEFAULT_HASHED_REVALIDATE_MS = 60_000
const SKIP_PREFIXES = ['/v1', '/v1beta', '/health', '/healthz', '/api', '/internal', '/admin']

/** Global bounded LRU file cache: `${distRoot}\0${relPosix}` -> CacheEntry */
const fileCache = new Map()
const inflightLoads = new Map()
let totalCachedBytes = 0
let clearGeneration = 0

function distRoot(projectRoot) {
  return path.resolve(projectRoot, 'web', 'dist')
}

function cacheKeyOf(root, rel) {
  return `${root}\0${rel}`
}

function deleteCacheKey(key) {
  const existing = fileCache.get(key)
  if (!existing) return
  fileCache.delete(key)
  totalCachedBytes = Math.max(0, totalCachedBytes - existing.bytes)
}

function touchCacheKey(key, entry) {
  fileCache.delete(key)
  fileCache.set(key, entry)
}

function setCacheEntry(key, entry, { maxCacheBytes, maxCacheEntries, maxSingleEntryBytes }) {
  const byteCap = Math.max(0, Number(maxCacheBytes) || 0)
  const entryCap = Math.max(0, Number(maxCacheEntries) || 0)
  const singleCap = Math.min(byteCap, Math.max(0, Number(maxSingleEntryBytes) || 0))
  deleteCacheKey(key)
  if (entry.bytes <= 0 || byteCap <= 0 || entryCap <= 0 || entry.bytes > singleCap) {
    return false
  }
  while (fileCache.size >= entryCap || totalCachedBytes + entry.bytes > byteCap) {
    const oldestKey = fileCache.keys().next().value
    if (oldestKey === undefined) break
    deleteCacheKey(oldestKey)
  }
  fileCache.set(key, entry)
  totalCachedBytes += entry.bytes
  return true
}

export function shouldSkipWebDistPath(pathname) {
  const p = String(pathname || '')
  if (!p || p === '/') return true
  for (const prefix of SKIP_PREFIXES) {
    if (p === prefix || p.startsWith(prefix + '/')) return true
  }
  return false
}

export function clearWebDistCache(projectRoot) {
  clearGeneration += 1
  if (projectRoot == null) {
    fileCache.clear()
    inflightLoads.clear()
    totalCachedBytes = 0
    return
  }
  const prefix = `${distRoot(projectRoot)}\0`
  for (const key of [...fileCache.keys()]) {
    if (key.startsWith(prefix)) deleteCacheKey(key)
  }
  for (const key of [...inflightLoads.keys()]) {
    if (key.startsWith(prefix)) inflightLoads.delete(key)
  }
}

export function getWebDistCacheStats() {
  return { entries: fileCache.size, bytes: totalCachedBytes }
}

function pathWithinDir(candidate, dir) {
  const prefix = dir.endsWith(path.sep) ? dir : dir + path.sep
  return candidate.startsWith(prefix)
}

async function readSidecarIfFresh(sidecarPath, realRoot, sourceStat, rawLength) {
  try {
    const sStat = await fsp.stat(sidecarPath)
    if (!sStat.isFile() || sStat.size <= 0 || sStat.size >= rawLength) return null
    if (sStat.mtimeMs + SIDECAR_MTIME_SLACK_MS < sourceStat.mtimeMs) return null
    const realSidecar = await fsp.realpath(sidecarPath)
    if (!pathWithinDir(realSidecar, realRoot)) return null
    const buf = await fsp.readFile(realSidecar)
    if (buf.byteLength === 0 || buf.byteLength >= rawLength) return null
    return buf
  } catch {
    return null
  }
}

async function loadEntryFromDisk(root, fullPath, rel, knownStat = null) {
  let realRoot
  try {
    realRoot = await fsp.realpath(root)
  } catch {
    return null
  }
  let stat = knownStat
  if (!stat) {
    try {
      stat = await fsp.stat(fullPath)
    } catch {
      return null
    }
  }
  if (!stat.isFile()) return null

  let realFull
  try {
    realFull = await fsp.realpath(fullPath)
  } catch {
    return null
  }
  if (!pathWithinDir(realFull, realRoot)) return null

  let body
  try {
    body = await fsp.readFile(realFull)
  } catch {
    return null
  }

  const ext = path.extname(rel).toLowerCase()
  const hash = crypto.createHash('sha256').update(body).digest('hex').slice(0, 16)
  const etag = `W/"${hash}-${body.byteLength}"`
  let br = null
  let gzip = null
  let precompressedBr = false
  let precompressedGz = false

  if (COMPRESSIBLE_EXTS.has(ext) && body.byteLength > 0) {
    const [sideBr, sideGz] = await Promise.all([
      readSidecarIfFresh(`${fullPath}.br`, realRoot, stat, body.byteLength),
      readSidecarIfFresh(`${fullPath}.gz`, realRoot, stat, body.byteLength),
    ])
    if (sideBr) {
      br = sideBr
      precompressedBr = true
    } else if (body.byteLength > BROTLI_MIN_BYTES) {
      try {
        const compressed = await brotliCompressAsync(body, {
          params: {
            [zlib.constants.BROTLI_PARAM_QUALITY]: BROTLI_QUALITY,
            [zlib.constants.BROTLI_PARAM_MODE]: zlib.constants.BROTLI_MODE_TEXT,
            [zlib.constants.BROTLI_PARAM_SIZE_HINT]: body.byteLength,
          },
        })
        if (compressed.byteLength < body.byteLength) br = compressed
      } catch {}
    }

    if (sideGz) {
      gzip = sideGz
      precompressedGz = true
    } else {
      try {
        const compressed = await gzipAsync(body, { level: 6 })
        if (compressed.byteLength < body.byteLength) gzip = compressed
      } catch {}
    }
  }

  return {
    body,
    br,
    gzip,
    precompressedBr,
    precompressedGz,
    bytes: body.byteLength + (br?.byteLength || 0) + (gzip?.byteLength || 0),
    mtimeMs: stat.mtimeMs,
    size: stat.size,
    checkedAt: Date.now(),
    etag,
    contentType: MIME[ext] || 'application/octet-stream',
    cacheControl: cacheControl(rel, ext),
  }
}

async function resolveAssetEntry(root, rel, opts = {}) {
  const fullPath = path.resolve(root, rel)
  if (!pathWithinDir(fullPath, root)) return null

  const hashedRevalidateMs = opts.hashedRevalidateMs ?? DEFAULT_HASHED_REVALIDATE_MS
  const cacheLimits = {
    maxCacheBytes: opts.maxCacheBytes ?? DEFAULT_MAX_CACHE_BYTES,
    maxCacheEntries: opts.maxCacheEntries ?? DEFAULT_MAX_CACHE_ENTRIES,
    maxSingleEntryBytes: opts.maxSingleEntryBytes ?? DEFAULT_MAX_SINGLE_ENTRY_BYTES,
  }
  const key = cacheKeyOf(root, rel)
  const isHashed = rel.startsWith('assets/')
  const now = Date.now()
  const cached = fileCache.get(key)

  if (cached) {
    if (isHashed && hashedRevalidateMs > 0 && now - cached.checkedAt < hashedRevalidateMs) {
      touchCacheKey(key, cached)
      return cached
    }
    let stat
    try {
      stat = await fsp.stat(fullPath)
    } catch {
      deleteCacheKey(key)
      return null
    }
    if (!stat.isFile()) {
      deleteCacheKey(key)
      return null
    }
    if (stat.mtimeMs === cached.mtimeMs && stat.size === cached.size) {
      cached.checkedAt = now
      touchCacheKey(key, cached)
      return cached
    }
    return loadWithSingleflight(key, root, fullPath, rel, stat, cacheLimits)
  }

  return loadWithSingleflight(key, root, fullPath, rel, null, cacheLimits)
}

function loadWithSingleflight(key, root, fullPath, rel, knownStat, cacheLimits) {
  const existing = inflightLoads.get(key)
  if (existing) return existing
  const gen = clearGeneration
  const promise = loadEntryFromDisk(root, fullPath, rel, knownStat)
    .then((entry) => {
      if (gen === clearGeneration) {
        if (entry) setCacheEntry(key, entry, cacheLimits)
        else deleteCacheKey(key)
      }
      return entry
    })
    .finally(() => {
      if (inflightLoads.get(key) === promise) inflightLoads.delete(key)
    })
  inflightLoads.set(key, promise)
  return promise
}

// 安装脚本和文档的入口是 /cc#/login（hash 路由，服务端只看到 /cc）。
// /console 是旧入口，继续认。这两条都落到 index.html，且不能进长期缓存。
const CONSOLE_ENTRIES = new Set(['/cc', '/cc/', '/console', '/console/'])

export function isConsoleEntry(pathname) {
  return CONSOLE_ENTRIES.has(String(pathname || ''))
}

function relativePath(pathname) {
  const raw = String(pathname || '')
  if (CONSOLE_ENTRIES.has(raw)) return 'index.html'
  // 非法 % 序列不应冒泡成 500；当找不到文件处理。
  let decoded
  try {
    decoded = decodeURIComponent(raw.replace(/^\/+/, ''))
  } catch {
    return ''
  }
  if (!decoded || decoded.includes('\0') || decoded.includes('\\')) return ''
  const segments = decoded.split('/')
  for (const seg of segments) {
    if (!seg || seg === '.' || seg === '..') return ''
  }
  return decoded
}

// Vite 把内容哈希写进 assets/ 下的文件名，内容变了 URL 就变，可以永久缓存；
// index.html 必须每次重新取，才能拿到新的哈希文件名。
function cacheControl(rel, ext) {
  if (ext === '.html') return 'no-store'
  if (rel.startsWith('assets/')) return 'public, max-age=31536000, immutable'
  return 'public, max-age=86400'
}

function normalizeWeakEtag(tag) {
  const trimmed = String(tag || '').trim()
  return trimmed.startsWith('W/') || trimmed.startsWith('w/') ? trimmed.slice(2).trim() : trimmed
}

function ifNoneMatchMatches(header, etag) {
  if (!header) return false
  const raw = String(header).trim()
  if (!raw) return false
  if (raw === '*') return true
  const target = normalizeWeakEtag(etag)
  for (const part of raw.split(',')) {
    const token = part.trim()
    if (!token) continue
    if (token === '*' || normalizeWeakEtag(token) === target) return true
  }
  return false
}

export async function tryServeWebDist(res, projectRoot, pathname, req = res?.req, opts = undefined) {
  const raw = String(pathname || '')
  if (shouldSkipWebDistPath(raw)) return false

  const rel = relativePath(raw)
  if (!rel) return false

  const entry = await resolveAssetEntry(distRoot(projectRoot), rel, opts)
  if (!entry) return false

  const headers = {
    'content-type': entry.contentType,
    'cache-control': entry.cacheControl,
    etag: entry.etag,
  }
  const available = []
  if (entry.br) available.push('br')
  if (entry.gzip) available.push('gzip')
  if (available.length > 0) headers.vary = 'Accept-Encoding'

  const reqHeaders = req?.headers || {}
  if (ifNoneMatchMatches(reqHeaders['if-none-match'], entry.etag)) {
    res.writeHead(304, headers)
    res.end()
    return true
  }

  const isHead = String(req?.method || '').toUpperCase() === 'HEAD'
  const chosen = available.length > 0 ? negotiateEncoding(reqHeaders['accept-encoding'], available) : null
  if (chosen === 'br' && entry.br) {
    headers['content-encoding'] = 'br'
    headers['content-length'] = String(entry.br.byteLength)
    res.writeHead(200, headers)
    res.end(isHead ? undefined : entry.br)
    return true
  }
  if (chosen === 'gzip' && entry.gzip) {
    headers['content-encoding'] = 'gzip'
    headers['content-length'] = String(entry.gzip.byteLength)
    res.writeHead(200, headers)
    res.end(isHead ? undefined : entry.gzip)
    return true
  }

  headers['content-length'] = String(entry.body.byteLength)
  res.writeHead(200, headers)
  res.end(isHead ? undefined : entry.body)
  return true
}
