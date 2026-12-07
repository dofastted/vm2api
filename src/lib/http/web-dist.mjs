import crypto from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'
import zlib from 'node:zlib'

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
const MAX_CACHED_DIST_DIRS = 32
const SKIP_PREFIXES = ['/v1', '/v1beta', '/health', '/healthz', '/api', '/internal', '/admin']
const distCache = new Map() // resolved distDir -> Map<relPosix, CacheEntry>

function distRoot(projectRoot) {
  return path.resolve(projectRoot, 'web', 'dist')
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
  if (projectRoot == null) {
    distCache.clear()
    return
  }
  distCache.delete(distRoot(projectRoot))
}

function buildEntry(fullPath, rel) {
  const body = fs.readFileSync(fullPath)
  const ext = path.extname(rel).toLowerCase()
  const hash = crypto.createHash('sha256').update(body).digest('hex').slice(0, 16)
  const etag = `W/"${hash}-${body.length}"`
  let gzip = null
  if (COMPRESSIBLE_EXTS.has(ext) && body.length > 0) {
    const compressed = zlib.gzipSync(body, { level: 6 })
    if (compressed.length < body.length) gzip = compressed
  }
  return {
    body,
    gzip,
    etag,
    contentType: MIME[ext] || 'application/octet-stream',
    cacheControl: cacheControl(rel, ext),
  }
}

function loadDistIndex(root) {
  const cached = distCache.get(root)
  if (cached) return cached

  try {
    if (!fs.statSync(root).isDirectory()) return null
  } catch {
    return null
  }

  const prefix = root.endsWith(path.sep) ? root : root + path.sep
  const entries = new Map()
  const walk = (dir, relBase) => {
    let items
    try {
      items = fs.readdirSync(dir, { withFileTypes: true })
    } catch {
      return
    }
    for (const ent of items) {
      const fullPath = path.resolve(dir, ent.name)
      if (!fullPath.startsWith(prefix)) continue
      const rel = relBase ? `${relBase}/${ent.name}` : ent.name
      if (ent.isDirectory()) {
        walk(fullPath, rel)
      } else if (ent.isFile()) {
        try {
          entries.set(rel, buildEntry(fullPath, rel))
        } catch {}
      }
    }
  }
  walk(root, '')

  if (distCache.size >= MAX_CACHED_DIST_DIRS) {
    const oldest = distCache.keys().next().value
    if (oldest !== undefined) distCache.delete(oldest)
  }
  distCache.set(root, entries)
  return entries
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

function acceptsGzip(header) {
  if (!header) return false
  for (const part of String(header).split(',')) {
    const [encRaw, ...params] = part.trim().toLowerCase().split(';')
    const enc = encRaw.trim()
    if (enc !== 'gzip' && enc !== '*') continue
    let q = 1
    for (const param of params) {
      const [k, v] = param.trim().split('=')
      if (k === 'q' && v !== undefined) {
        const parsed = Number(v)
        if (Number.isFinite(parsed)) q = parsed
      }
    }
    if (q > 0) return true
  }
  return false
}

export function tryServeWebDist(res, projectRoot, pathname, req = res?.req) {
  const raw = String(pathname || '')
  if (shouldSkipWebDistPath(raw)) return false

  const rel = relativePath(raw)
  if (!rel) return false

  const index = loadDistIndex(distRoot(projectRoot))
  if (!index) return false

  const entry = index.get(rel)
  if (!entry) return false

  const headers = {
    'content-type': entry.contentType,
    'cache-control': entry.cacheControl,
    etag: entry.etag,
  }
  if (entry.gzip) headers.vary = 'Accept-Encoding'

  const reqHeaders = req?.headers || {}
  if (ifNoneMatchMatches(reqHeaders['if-none-match'], entry.etag)) {
    res.writeHead(304, headers)
    res.end()
    return true
  }

  if (entry.gzip && acceptsGzip(reqHeaders['accept-encoding'])) {
    headers['content-encoding'] = 'gzip'
    headers['content-length'] = String(entry.gzip.length)
    res.writeHead(200, headers)
    res.end(entry.gzip)
    return true
  }

  headers['content-length'] = String(entry.body.length)
  res.writeHead(200, headers)
  res.end(entry.body)
  return true
}
