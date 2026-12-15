#!/usr/bin/env node
// Frontend contract check: which /api/panel calls in web/src does the Rust route table cover?
//
//   node scheduler/crates/vm2-panel/tools/frontend_coverage.mjs [web/src] [--json]
//
// 1. Reads the route table from src/routes/*.rs (`get("/api/panel/...")...done(),` entries).
// 2. Tokenizes every non-test .ts/.tsx file under web/src: string and template literals (with
//    nested templates), resolving `${NAME}` when NAME is a same-file constant holding an
//    /api/panel path. Other placeholders become a path parameter (whole segment) or a wildcard.
// 3. Detects the HTTP method from a nearby `method: 'POST'` (default GET).
// 4. Matches each call shape against the table and prints coverage plus the unported list.
// Exit code 1 when a frontend call matches no Rust route at all.
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

const here = path.dirname(fileURLToPath(import.meta.url))
const crateDir = path.resolve(here, '..')
const args = process.argv.slice(2)
const asJson = args.includes('--json')
const webSrc = path.resolve(args.find((a) => !a.startsWith('--')) || path.join(crateDir, '../../../web/src'))

// ------------------------------------------------------------------ route table
const routes = []
for (const file of fs.readdirSync(path.join(crateDir, 'src/routes'))) {
  if (!file.endsWith('.rs') || file === 'mod.rs' || file === 'spec.rs') continue
  const text = fs.readFileSync(path.join(crateDir, 'src/routes', file), 'utf8')
  // One entry per `get("...")` call; rustfmt may wrap the `.flag()` chain over several lines.
  for (const m of text.matchAll(/^\s*(get|post|put|patch|delete)\("([^"]+)"\)((?:\s*\.[a-z_]+\(\))*)\s*,/gm)) {
    routes.push({
      method: m[1].toUpperCase(),
      path: m[2],
      group: file.replace(/\.rs$/, ''),
      done: m[3].includes('.done()'),
      ws: m[3].includes('.ws()'),
      sse: m[3].includes('.sse()'),
    })
  }
}
const escapeRe = (s) => s.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')
for (const r of routes) {
  r.re = new RegExp(`^${r.path.split('/').map((seg) => (seg.startsWith(':') ? '[^/]+' : escapeRe(seg))).join('/')}$`)
  r.sample = r.path.replace(/:[A-Za-z]+/g, 'PARAM')
}

// ------------------------------------------------------------------ JS literal tokenizer
const PARAM = '\u0001'
const WILD = '\u0002'

/** Returns [{ start, end, parts: [string | {expr}] }] for every string/template literal. */
function literals(src) {
  const out = []
  let i = 0
  const n = src.length
  function readTemplate() {
    // src[i] === '`'
    const start = i
    i += 1
    const parts = []
    let buf = ''
    while (i < n) {
      const c = src[i]
      if (c === '\\') {
        buf += src.slice(i, i + 2)
        i += 2
        continue
      }
      if (c === '`') {
        i += 1
        break
      }
      if (c === '$' && src[i + 1] === '{') {
        if (buf) parts.push(buf)
        buf = ''
        i += 2
        const exprStart = i
        let depth = 1
        while (i < n && depth > 0) {
          const d = src[i]
          if (d === '`') {
            const inner = readTemplate()
            out.push(inner)
            continue
          }
          if (d === '"' || d === "'") {
            readQuoted()
            continue
          }
          if (d === '{') depth += 1
          else if (d === '}') depth -= 1
          i += 1
        }
        parts.push({ expr: src.slice(exprStart, i - 1).trim() })
        continue
      }
      buf += c
      i += 1
    }
    if (buf) parts.push(buf)
    return { start, end: i, parts }
  }
  function readQuoted() {
    const q = src[i]
    const start = i
    i += 1
    let buf = ''
    while (i < n && src[i] !== q) {
      if (src[i] === '\\') {
        buf += src[i + 1]
        i += 2
        continue
      }
      if (src[i] === '\n') break
      buf += src[i]
      i += 1
    }
    i += 1
    return { start, end: i, parts: [buf] }
  }
  while (i < n) {
    const c = src[i]
    if (c === '/' && src[i + 1] === '/') {
      while (i < n && src[i] !== '\n') i += 1
      continue
    }
    if (c === '/' && src[i + 1] === '*') {
      const e = src.indexOf('*/', i + 2)
      i = e < 0 ? n : e + 2
      continue
    }
    if (c === '`') {
      out.push(readTemplate())
      continue
    }
    if (c === '"' || c === "'") {
      out.push(readQuoted())
      continue
    }
    i += 1
  }
  return out
}

function walk(dir, acc = []) {
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const p = path.join(dir, entry.name)
    if (entry.isDirectory()) {
      if (entry.name === '__tests__' || entry.name === 'node_modules') continue
      walk(p, acc)
    } else if (/\.(ts|tsx)$/.test(entry.name) && !/\.(test|spec)\.tsx?$/.test(entry.name) && !entry.name.endsWith('.d.ts')) {
      acc.push(p)
    }
  }
  return acc
}

// ------------------------------------------------------------------ extract call shapes
const calls = []
for (const file of walk(webSrc)) {
  const src = fs.readFileSync(file, 'utf8')
  const lits = literals(src)
  // Same-file constants: `const NAME = '/api/panel...'` or a template.
  const consts = new Map()
  const QUERY_LIKE = /^(qs|query|search|suffix|params|queryString|q)$|toString\(\)|^['"`]\?/i
  const render = (lit, depth = 0) =>
    lit.parts
      .map((p, idx) => {
        if (typeof p === 'string') return p
        const id = p.expr
        if (/^[A-Za-z_$][\w$]*$/.test(id) && consts.has(id) && depth < 4) return consts.get(id)
        // `${qs}`-style suffixes are query strings, not path.
        if (QUERY_LIKE.test(id) || id.includes('?')) return ''
        const prev = idx > 0 ? lit.parts[idx - 1] : ''
        const last = idx === lit.parts.length - 1
        // A trailing placeholder glued to a non-slash (`/device${path}`) may carry more segments.
        if (last && typeof prev === 'string' && prev && !prev.endsWith('/')) return WILD
        return /^(encodeURIComponent\()?[A-Za-z_$][\w$.?]*(\))?$/.test(id) ? PARAM : WILD
      })
      .join('')
  const constOf = new Map() // literal start -> const name
  for (const lit of lits) {
    const before = src.slice(Math.max(0, lit.start - 80), lit.start)
    const m = before.match(/(?:const|let|var)\s+([A-Za-z_$][\w$]*)\s*(?::\s*[\w<>[\]|' ]+)?=\s*$/)
    if (!m) continue
    const value = render(lit)
    if (value.startsWith('/api/panel')) {
      consts.set(m[1], value)
      constOf.set(lit.start, m[1])
    }
  }
  // Constants other literals extend (`${base}/containers`) are prefixes, not call sites.
  const bases = new Set()
  for (const lit of lits) {
    const first = lit.parts[0]
    if (first && typeof first === 'object' && consts.has(first.expr)) bases.add(first.expr)
  }
  // Root constants handed to components as props (`shopApiRoot={geminiShopRoot}`) are prefixes too.
  for (const name of consts.keys()) {
    if (new RegExp(`=\\{\\s*${name}\\s*\\}`).test(src) || /(Root|ROOT|Base|BASE|Prefix|PREFIX)$/.test(name)) bases.add(name)
  }
  for (const lit of lits) {
    let value = render(lit)
    const at = value.indexOf('/api/panel')
    if (at < 0) continue
    if (at > 0 && !/^[\u0001\u0002]*$/.test(value.slice(0, at))) continue // part of a larger string (URLs, prose)
    value = value.slice(at)
    value = value.split('?')[0].split('#')[0]
    // A placeholder starting a query string (e.g. `${qs}`) at the very end is not part of the path.
    const after = src.slice(lit.end, lit.end + 700)
    const nextLit = after.search(/['"`]\/api\/panel/)
    const window = nextLit > 0 ? after.slice(0, nextLit) : after
    const mm = window.match(/method\s*:\s*['"`](GET|POST|PUT|PATCH|DELETE)['"`]/i)
    const isBase = constOf.has(lit.start) && bases.has(constOf.get(lit.start))
    if (isBase && !value.endsWith(WILD)) value += WILD
    calls.push({
      file: path.relative(path.resolve(webSrc, '..'), file),
      line: src.slice(0, lit.start).split('\n').length,
      raw: value.replaceAll(PARAM, '${…}').replaceAll(WILD, '${*}'),
      shape: value,
      method: mm ? mm[1].toUpperCase() : null,
    })
  }
}

// ------------------------------------------------------------------ match
function shapeRegex(shape) {
  let re = '^'
  const segs = shape.split('/')
  segs.forEach((seg, i) => {
    if (i > 0) re += '/'
    if (seg === PARAM) re += '[^/]+'
    else re += seg
      .split(/([\u0001\u0002])/)
      .map((t) => (t === PARAM ? '[^/]*' : t === WILD ? '.*' : escapeRe(t)))
      .join('')
  })
  // A trailing slash or wildcard (`${ROOT}/` + dynamic) is a prefix.
  if (shape.endsWith('/') || shape.endsWith(WILD)) return new RegExp(re.replace(/\/?$/, '') + '(/.*)?$')
  return new RegExp(re + '$')
}

// Endpoints the rewrite drops on purpose (inventory `scope: drop`: Codex/GPT, API direct).
const dropped = JSON.parse(fs.readFileSync(path.join(crateDir, 'tests/golden/inventory.json'), 'utf8'))
  .filter((e) => e.scope === 'drop')
  .map((e) => ({ method: e.method, re: new RegExp(`^${e.path.split('/').map((seg) => (seg.startsWith(':') ? '[^/]+' : escapeRe(seg))).join('/')}$`), sample: e.path.replace(/:[A-Za-z]+/g, 'PARAM') }))

const results = []
for (const c of calls) {
  if (c.shape === '/api/panel' || c.shape === '/api/panel/') continue
  const re = shapeRegex(c.shape)
  const sample = c.shape.replaceAll(PARAM, 'PARAM').replaceAll(WILD, 'PARAM')
  const prefix = c.shape.endsWith('/') || c.shape.endsWith(WILD)
  let matched = routes.filter((r) => re.test(r.sample) || r.re.test(sample))
  if (!matched.length && prefix) {
    const p = c.shape.replace(new RegExp(`${WILD}$`), '')
    matched = routes.filter((r) => r.path.startsWith(p))
  }
  const byMethod = c.method ? matched.filter((r) => r.method === c.method) : matched
  results.push({ ...c, prefix, matched, byMethod })
}

const shapeKey = (r) => `${r.method || '*'} ${r.raw}`
const uniq = new Map()
for (const r of results) if (!uniq.has(shapeKey(r))) uniq.set(shapeKey(r), r)
const shapes = [...uniq.values()]
const exact = shapes.filter((s) => !s.prefix)
const isDropped = (s) => {
  const sample = s.shape.replaceAll(PARAM, 'PARAM').replaceAll(WILD, 'PARAM')
  const re = shapeRegex(s.shape)
  return dropped.some((d) => (!s.method || d.method === s.method) && (d.re.test(sample) || re.test(d.sample)))
}
const droppedShapes = exact.filter((s) => !s.matched.length && isDropped(s))
const unmatched = exact.filter((s) => !s.matched.length && !isDropped(s))
const methodMismatch = exact.filter((s) => s.matched.length && s.method && !s.byMethod.length)
const hitRoutes = new Set()
for (const s of exact) for (const r of s.method ? s.byMethod : s.matched) hitRoutes.add(`${r.method} ${r.path}`)
const hit = routes.filter((r) => hitRoutes.has(`${r.method} ${r.path}`))
const done = hit.filter((r) => r.done)
const pending = hit.filter((r) => !r.done)

const report = {
  route_table: { total: routes.length, implemented: routes.filter((r) => r.done).length },
  frontend: {
    call_sites: results.length,
    distinct_shapes: shapes.length,
    prefix_shapes: shapes.filter((s) => s.prefix).length,
    exact_shapes: exact.length,
    covered_shapes: exact.length - unmatched.length - droppedShapes.length,
    dropped_shapes: droppedShapes.map((s) => ({ method: s.method, path: s.raw, at: `${s.file}:${s.line}` })),
    unmatched_shapes: unmatched.map((s) => ({ method: s.method, path: s.raw, at: `${s.file}:${s.line}` })),
    method_mismatch: methodMismatch.map((s) => ({ method: s.method, path: s.raw, at: `${s.file}:${s.line}`, table: [...new Set(s.matched.map((r) => r.method))] })),
  },
  routes_used_by_frontend: hit.length,
  implemented_used_by_frontend: done.length,
  pending_used_by_frontend: pending.map((r) => `${r.method} ${r.path}`).sort(),
  routes_never_seen_in_frontend: routes.filter((r) => !hitRoutes.has(`${r.method} ${r.path}`)).map((r) => `${r.method} ${r.path}`).sort(),
}

if (asJson) {
  process.stdout.write(JSON.stringify(report, null, 2) + '\n')
} else {
  const pct = (a, b) => (b ? `${((a / b) * 100).toFixed(1)}%` : '-')
  console.log(`Rust route table: ${report.route_table.total} endpoints, ${report.route_table.implemented} implemented, ${report.route_table.total - report.route_table.implemented} answer 501`)
  console.log(`Frontend: ${report.frontend.call_sites} /api/panel literals -> ${report.frontend.distinct_shapes} distinct shapes (${report.frontend.prefix_shapes} prefix-only, ${report.frontend.exact_shapes} exact)`)
  const live = report.frontend.exact_shapes - droppedShapes.length
  console.log(`Exact shapes matched by a Rust route: ${report.frontend.covered_shapes}/${live} (${pct(report.frontend.covered_shapes, live)}); ${droppedShapes.length} more are dropped endpoints (Codex/API direct UI still in web/)`)
  console.log(`Rust routes reached by the frontend: ${hit.length}; implemented ${done.length}, pending (501) ${pending.length}`)
  if (droppedShapes.length) {
    console.log('\nFrontend calls to dropped endpoints (expected; the UI for them should be removed):')
    for (const s of report.frontend.dropped_shapes) console.log(`  ${s.method || '*'} ${s.path}   (${s.at})`)
  }
  if (unmatched.length) {
    console.log('\nFrontend calls with NO Rust route (gaps):')
    for (const s of report.frontend.unmatched_shapes) console.log(`  ${s.method || '*'} ${s.path}   (${s.at})`)
  }
  if (methodMismatch.length) {
    console.log('\nPath matched but detected method not in table:')
    for (const s of report.frontend.method_mismatch) console.log(`  ${s.method} ${s.path}   table has ${s.table.join(',')}   (${s.at})`)
  }
  console.log(`\nPending (501) endpoints the frontend calls: ${pending.length}`)
  for (const r of report.pending_used_by_frontend) console.log(`  ${r}`)
  console.log(`\nTable endpoints never seen in web/src: ${report.routes_never_seen_in_frontend.length} (integration API / scripts / dynamic paths)`)
}
process.exit(unmatched.length ? 1 : 0)
