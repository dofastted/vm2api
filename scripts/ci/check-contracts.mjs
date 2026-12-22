#!/usr/bin/env node
/**
 * Repo-level contract guard. Compares shared contract files against their byte-identical vendored
 * copies embedded by the Rust gateway. Exit 1 on any drift.
 *
 *   node scripts/ci/check-contracts.mjs
 */
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..')

// [source of truth, vendored copy].
export const COPY_PAIRS = [['contracts/routes.json', 'crates/gateway/gateway-bin/assets/routes.json']]
const SOURCE = 'contracts/extensions'
const ASSETS = 'crates/gateway/gateway-bin/assets/extensions'
// Keep in sync with CONTROL_PLANE_GROUPS and Compiled in route_manifest.rs.
const CONTROL_PLANE_GROUPS = new Set(['panel', 'oauth', 'vm_cluster', 'gemini_host', 'billing_shop', 'integration'])

function routeKey(method, pattern) {
  const parts = pattern.split('/').filter(Boolean)
  if (parts.includes('.') || parts.includes('..')) throw new Error(`invalid dot segment in ${method} ${pattern}`)
  if (pattern === '*') return `${method.toUpperCase()} *`
  const normalized = []
  for (const part of parts) {
    if (part.startsWith(':')) normalized.push('{}')
    else normalized.push(part.replace(/\{[^}]*\}/, '{}'))
    if (part === '**') break
  }
  return `${method.toUpperCase()} /${normalized.join('/')}`
}

function validateRoutes(routes, baseLength) {
  const seen = new Set()
  for (const [index, route] of routes.entries()) {
    const extension = index >= baseLength
    if (extension && !CONTROL_PLANE_GROUPS.has(route.group)) {
      throw new Error(`unsupported extension group ${route.group} for ${route.path}`)
    }
    for (const pattern of [route.path, ...(route.aliases ?? [])]) {
      const key = routeKey(route.method, pattern)
      if (extension && seen.has(key)) throw new Error(`duplicate extension route ${route.method} ${pattern}`)
      seen.add(key)
    }
  }
}

function extensionFiles(root, dir, surfaces = false) {
  const folder = path.join(root, dir)
  if (!fs.existsSync(folder)) return []
  return fs
    .readdirSync(folder)
    .filter((name) => name.endsWith('.json') && (dir === ASSETS || name.endsWith('.surfaces.json') === surfaces))
    .sort((a, b) => Buffer.compare(Buffer.from(a), Buffer.from(b)))
}

export function readContract(root, kind) {
  const doc = JSON.parse(fs.readFileSync(path.join(root, 'contracts', `${kind}.json`), 'utf8'))
  const baseLength = doc[kind]?.length
  for (const name of extensionFiles(root, SOURCE, kind === 'surfaces')) {
    const file = path.join(root, SOURCE, name)
    const ext = JSON.parse(fs.readFileSync(file, 'utf8'))
    if (ext.schema !== 1 || !Array.isArray(ext[kind])) throw new Error(`${file}: expected schema 1 and ${kind} array`)
    doc[kind].push(...ext[kind])
  }
  if (kind === 'routes') validateRoutes(doc.routes, baseLength)
  return doc
}

function copyPairs(root) {
  const names = new Set([...extensionFiles(root, SOURCE), ...extensionFiles(root, ASSETS)])
  return [...COPY_PAIRS, ...Array.from(names, (name) => [`${SOURCE}/${name}`, `${ASSETS}/${name}`])]
}

export const SCHEDULER_DOCKERFILES = ['Dockerfile', 'deploy/Dockerfile.arm64-control']

export function findDrift(root = REPO_ROOT, pairs = copyPairs(root)) {
  const drift = []
  for (const [source, copy] of pairs) {
    const read = (file) => (fs.existsSync(file) ? fs.readFileSync(file) : null)
    const a = read(path.join(root, source))
    const b = read(path.join(root, copy))
    if (!a || !b || !a.equals(b)) drift.push({ source, copy, sourceBytes: a?.length, copyBytes: b?.length })
  }
  return drift
}

function listRustSources(dir, out = []) {
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    if (entry.name === 'target' || entry.name === 'tests' || entry.name === 'benches' || entry.name === 'examples') {
      continue
    }
    const full = path.join(dir, entry.name)
    if (entry.isDirectory()) {
      listRustSources(full, out)
    } else if (entry.isFile() && entry.name.endsWith('.rs') && entry.name !== 'tests.rs') {
      out.push(full)
    }
  }
  return out
}

function stripRustCommentsAndCfgTest(source) {
  const tokens = []
  let i = 0
  const n = source.length
  while (i < n) {
    const ch = source[i]
    const next = source[i + 1]
    // Line comment
    if (ch === '/' && next === '/') {
      i += 2
      while (i < n && source[i] !== '\n') i++
      continue
    }
    // Nested block comment
    if (ch === '/' && next === '*') {
      let depth = 1
      i += 2
      while (i < n && depth > 0) {
        if (source[i] === '/' && source[i + 1] === '*') {
          depth++
          i += 2
        } else if (source[i] === '*' && source[i + 1] === '/') {
          depth--
          i += 2
        } else {
          i++
        }
      }
      tokens.push(' ')
      continue
    }
    // Raw string literal: r"...", r#"..."#, br#"..."#, cr#"..."#
    if (
      (ch === 'r' || ((ch === 'b' || ch === 'c') && next === 'r')) &&
      (source[ch === 'r' ? i + 1 : i + 2] === '"' || source[ch === 'r' ? i + 1 : i + 2] === '#')
    ) {
      const start = i
      let j = ch === 'r' ? i + 1 : i + 2
      let hashes = 0
      while (j < n && source[j] === '#') {
        hashes++
        j++
      }
      if (source[j] === '"') {
        j++
        const endSeq = `"${'#'.repeat(hashes)}`
        const close = source.indexOf(endSeq, j)
        i = close === -1 ? n : close + endSeq.length
        tokens.push(source.slice(start, i))
        continue
      }
    }
    // Normal / byte / c string literal
    if (ch === '"' || ((ch === 'b' || ch === 'c') && next === '"')) {
      const start = i
      i += ch === '"' ? 1 : 2
      while (i < n) {
        if (source[i] === '\\') {
          i += 2
        } else if (source[i] === '"') {
          i++
          break
        } else {
          i++
        }
      }
      tokens.push(source.slice(start, i))
      continue
    }
    // Char literal (avoid lifetimes like 'a / 'static)
    if (ch === "'" || (ch === 'b' && next === "'")) {
      const quotePos = ch === "'" ? i : i + 1
      if (source[quotePos + 1] === '\\') {
        let j = quotePos + 2
        while (j < n && source[j] !== "'" && source[j] !== '\n') j++
        if (source[j] === "'") {
          tokens.push(source.slice(i, j + 1))
          i = j + 1
          continue
        }
      } else if (quotePos + 2 < n && source[quotePos + 2] === "'" && source[quotePos + 1] !== '\n') {
        tokens.push(source.slice(i, quotePos + 3))
        i = quotePos + 3
        continue
      }
    }
    // #[cfg(test)] attribute -> skip attached item (until matching '}' or ';')
    if (ch === '#' && next === '[') {
      let j = i + 2
      let bracketDepth = 1
      while (j < n && bracketDepth > 0) {
        if (source[j] === '[') bracketDepth++
        else if (source[j] === ']') bracketDepth--
        j++
      }
      const attr = source.slice(i, j).replace(/\s+/g, '')
      if (attr === '#[cfg(test)]') {
        i = j
        // Skip chained attributes & whitespace before the item
        while (i < n) {
          if (/\s/.test(source[i])) {
            i++
          } else if (source[i] === '/' && source[i + 1] === '/') {
            while (i < n && source[i] !== '\n') i++
          } else if (source[i] === '/' && source[i + 1] === '*') {
            let d = 1
            i += 2
            while (i < n && d > 0) {
              if (source[i] === '/' && source[i + 1] === '*') {
                d++
                i += 2
              } else if (source[i] === '*' && source[i + 1] === '/') {
                d--
                i += 2
              } else i++
            }
          } else if (source[i] === '#' && source[i + 1] === '[') {
            let bd = 1
            i += 2
            while (i < n && bd > 0) {
              if (source[i] === '[') bd++
              else if (source[i] === ']') bd--
              i++
            }
          } else {
            break
          }
        }
        // Skip the item itself (up to ';' or balanced '{ ... }')
        let braceDepth = 0
        let enteredBlock = false
        while (i < n) {
          const c = source[i]
          const nx = source[i + 1]
          if (c === '/' && nx === '/') {
            while (i < n && source[i] !== '\n') i++
            continue
          }
          if (c === '/' && nx === '*') {
            let d = 1
            i += 2
            while (i < n && d > 0) {
              if (source[i] === '/' && source[i + 1] === '*') {
                d++
                i += 2
              } else if (source[i] === '*' && source[i + 1] === '/') {
                d--
                i += 2
              } else i++
            }
            continue
          }
          if (
            (c === 'r' || ((c === 'b' || c === 'c') && nx === 'r')) &&
            (source[c === 'r' ? i + 1 : i + 2] === '"' || source[c === 'r' ? i + 1 : i + 2] === '#')
          ) {
            let k = c === 'r' ? i + 1 : i + 2
            let h = 0
            while (k < n && source[k] === '#') {
              h++
              k++
            }
            if (source[k] === '"') {
              const endSeq = `"${'#'.repeat(h)}`
              const close = source.indexOf(endSeq, k + 1)
              i = close === -1 ? n : close + endSeq.length
              continue
            }
          }
          if (c === '"' || ((c === 'b' || c === 'c') && nx === '"')) {
            i += c === '"' ? 1 : 2
            while (i < n) {
              if (source[i] === '\\') i += 2
              else if (source[i] === '"') {
                i++
                break
              } else i++
            }
            continue
          }
          if (c === "'" && source[i + 1] === '\\') {
            let k = i + 2
            while (k < n && source[k] !== "'" && source[k] !== '\n') k++
            if (source[k] === "'") {
              i = k + 1
              continue
            }
          } else if (c === "'" && i + 2 < n && source[i + 2] === "'" && source[i + 1] !== '\n') {
            i += 3
            continue
          }
          if (c === '{') {
            braceDepth++
            enteredBlock = true
          } else if (c === '}') {
            braceDepth--
            if (enteredBlock && braceDepth === 0) {
              i++
              break
            }
          } else if (c === ';' && !enteredBlock) {
            i++
            break
          }
          i++
        }
        tokens.push(' ')
        continue
      }
    }
    tokens.push(ch)
    i++
  }
  return tokens.join('')
}

export function findCrossDirRustIncludes(root = REPO_ROOT) {
  const cratesDir = path.join(root, 'crates')
  if (!fs.existsSync(cratesDir)) return []
  const rsFiles = listRustSources(cratesDir)
  const includeRe = /\binclude_(?:str|bytes)!\s*\(\s*"([^"]+)"\s*\)/g
  const results = []
  for (const rsFile of rsFiles) {
    const raw = fs.readFileSync(rsFile, 'utf8')
    if (!raw.includes('include_str!') && !raw.includes('include_bytes!')) continue
    const stripped = stripRustCommentsAndCfgTest(raw)
    for (const m of stripped.matchAll(includeRe)) {
      const includeArg = m[1]
      const resolved = path.resolve(path.dirname(rsFile), includeArg)
      const relToCrates = path.relative(cratesDir, resolved)
      if (!relToCrates.startsWith('..') && !path.isAbsolute(relToCrates)) continue
      const repoRel = path.relative(root, resolved).split(path.sep).join('/')
      const rsRel = path.relative(root, rsFile).split(path.sep).join('/')
      results.push({ rsFile: rsRel, includeArg, repoRel })
    }
  }
  return results
}

function parseSchedulerStageCopies(dockerfileBody) {
  const logicalLines = []
  let acc = ''
  for (const rawLine of dockerfileBody.split(/\r?\n/)) {
    const trimmed = rawLine.trim()
    if (!acc && (!trimmed || trimmed.startsWith('#'))) continue
    if (trimmed.endsWith('\\')) {
      acc += `${trimmed.slice(0, -1)} `
    } else {
      logicalLines.push((acc + trimmed).trim())
      acc = ''
    }
  }
  if (acc.trim()) logicalLines.push(acc.trim())

  let inScheduler = false
  let workdir = '/'
  const copies = []
  for (const line of logicalLines) {
    const fromMatch = /^FROM\s+(?:--\S+\s+)*\S+(?:\s+AS\s+(\S+))?/i.exec(line)
    if (fromMatch) {
      inScheduler = fromMatch[1] === 'scheduler'
      if (inScheduler) workdir = '/'
      continue
    }
    if (!inScheduler) continue
    const wdMatch = /^WORKDIR\s+(\S+)/i.exec(line)
    if (wdMatch) {
      workdir = path.posix.resolve(workdir, wdMatch[1])
      continue
    }
    if (/^COPY\s+/i.test(line)) {
      const parts = line.split(/\s+/).slice(1)
      let fromExternalStage = false
      const args = []
      for (const p of parts) {
        if (p.startsWith('--from=')) fromExternalStage = true
        else if (p.startsWith('--')) continue
        else args.push(p)
      }
      if (fromExternalStage || args.length < 2) continue
      const rawDest = args[args.length - 1]
      const destEndsSlash = rawDest.endsWith('/')
      const resolvedDest = path.posix.resolve(workdir, rawDest)
      for (const rawSrc of args.slice(0, -1)) {
        const src = rawSrc.replace(/^\.\//, '').replace(/\/+$/, '')
        copies.push({ src, dest: resolvedDest, destEndsSlash, workdir })
      }
    }
  }
  return { workdir, copies }
}

function resolveCopiedContainerPath(stage, repoRel) {
  for (const { src, dest, destEndsSlash } of stage.copies) {
    if (src === '.' || src === '') {
      return path.posix.join(dest, repoRel)
    }
    if (src === repoRel) {
      return destEndsSlash ? path.posix.join(dest, path.posix.basename(src)) : dest
    }
    if (repoRel.startsWith(`${src}/`)) {
      const subPath = repoRel.slice(src.length + 1)
      return path.posix.join(dest, subPath)
    }
  }
  return null
}

function isIncludedFileCovered(stage, includeEntry) {
  const rsContainerPath = resolveCopiedContainerPath(stage, includeEntry.rsFile)
  if (!rsContainerPath) return false
  const containerPath = path.posix.resolve(path.posix.dirname(rsContainerPath), includeEntry.includeArg)
  return stage.copies.some(({ src, dest, destEndsSlash }) => {
    if (src === '.' || src === '') {
      return path.posix.join(dest, includeEntry.repoRel) === containerPath
    }
    if (src === includeEntry.repoRel) {
      if (dest === containerPath) return true
      if (destEndsSlash && path.posix.join(dest, path.posix.basename(src)) === containerPath) return true
    }
    if (includeEntry.repoRel.startsWith(`${src}/`)) {
      const subPath = includeEntry.repoRel.slice(src.length + 1)
      if (path.posix.join(dest, subPath) === containerPath) return true
    }
    return false
  })
}

export function findUncoveredRustIncludes(
  root = REPO_ROOT,
  dockerfiles = SCHEDULER_DOCKERFILES,
  includes = findCrossDirRustIncludes(root),
) {
  const missing = []
  for (const rel of dockerfiles) {
    const body = fs.readFileSync(path.join(root, rel), 'utf8')
    const stage = parseSchedulerStageCopies(body)
    const seen = new Set()
    for (const inc of includes) {
      if (seen.has(inc.repoRel)) continue
      seen.add(inc.repoRel)
      if (!isIncludedFileCovered(stage, inc)) {
        missing.push({ dockerfile: rel, rsFile: inc.rsFile, repoRel: inc.repoRel })
      }
    }
  }
  return missing
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  readContract(REPO_ROOT, 'routes')
  const pairs = copyPairs(REPO_ROOT)
  const drift = findDrift(REPO_ROOT, pairs)
  for (const d of drift) {
    console.error(
      `[check-contracts] DRIFT ${d.source} (${d.sourceBytes ?? 'missing'}) != ${d.copy} (${d.copyBytes ?? 'missing'})`,
    )
  }
  const includes = findCrossDirRustIncludes()
  const legacyIncludes = includes.filter((inc) => inc.repoRel.startsWith('legacy/'))
  for (const inc of legacyIncludes) {
    console.error(`[check-contracts] Rust build depends on legacy asset: ${inc.rsFile} -> ${inc.repoRel}`)
  }
  const missingIncludes = findUncoveredRustIncludes(REPO_ROOT, SCHEDULER_DOCKERFILES, includes)
  for (const m of missingIncludes) {
    console.error(
      `[check-contracts] MISSING DOCKERFILE COPY in ${m.dockerfile}: ${m.repoRel} (included by ${m.rsFile})`,
    )
  }
  if (drift.length || missingIncludes.length || legacyIncludes.length) process.exit(1)
  console.log(
    `[check-contracts] OK ${pairs.length} vendored copies byte-identical; ${SCHEDULER_DOCKERFILES.length} Dockerfiles cover all cross-dir Rust includes`,
  )
}
