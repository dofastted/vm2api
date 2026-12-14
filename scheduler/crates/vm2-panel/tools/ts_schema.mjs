#!/usr/bin/env node
// Frontend response types → JSON Schema (P9 contract check). No TypeScript dependency: a small
// parser for the type syntax the console uses (aliases, interfaces + extends, object / tuple /
// array / union / intersection / literal types, index signatures, mapped types, Record / Partial /
// Required / Readonly / Pick / Omit / Array / NonNullable / Promise, `typeof X[number]`).
//
//   node scheduler/crates/vm2-panel/tools/ts_schema.mjs <web/src> <inventory/panel-api.json> <out.json>
//
// Output: { defs: { Name: schema }, routes: [{ method, path, type, schema, from }], unresolved,
// collisions }. `routes` maps every `api<T>(path, { method })` / `cragDeviceApi<T>(…)` call in
// web/src (non-test) whose path resolves to one kept route to the schema of T — the value
// `api()` returns, i.e. the body's `data` when present (lib/api.ts `unwrapEnvelope`). Routes
// without a typed call site fall back to the inventory's `response_type` when it parses.
// Schema dialect (checked by tests/p9_schema.rs): $ref (#/defs/…), type, const, properties,
// required, additionalProperties (bool | schema), items, anyOf, allOf; `{}` = anything.
import fs from 'node:fs'
import path from 'node:path'

const [, , WEB_SRC, INVENTORY, OUT] = process.argv
if (!WEB_SRC || !INVENTORY || !OUT) {
  console.error('usage: node ts_schema.mjs <web/src> <panel-api.json> <out.json>')
  process.exit(2)
}

// ------------------------------------------------------------------ tokenizer
function tokenize(src) {
  const toks = []
  let i = 0
  let nl = false
  const n = src.length
  const push = (t, v) => {
    toks.push({ t, v, nl })
    nl = false
  }
  while (i < n) {
    const c = src[i]
    if (c === '\n') {
      nl = true
      i++
      continue
    }
    if (c === ' ' || c === '\t' || c === '\r') {
      i++
      continue
    }
    if (c === '/' && src[i + 1] === '/') {
      while (i < n && src[i] !== '\n') i++
      continue
    }
    if (c === '/' && src[i + 1] === '*') {
      const e = src.indexOf('*/', i + 2)
      i = e < 0 ? n : e + 2
      continue
    }
    if (c === "'" || c === '"') {
      let j = i + 1
      let s = ''
      while (j < n && src[j] !== c) {
        if (src[j] === '\\') {
          s += src[j + 1]
          j += 2
        } else s += src[j++]
      }
      push('str', s)
      i = j + 1
      continue
    }
    if (c === '`') {
      // Template: raw text with `${…}` (nested braces / templates) kept as a placeholder marker.
      let j = i + 1
      let s = ''
      while (j < n && src[j] !== '`') {
        if (src[j] === '\\') {
          s += src[j + 1]
          j += 2
        } else if (src[j] === '$' && src[j + 1] === '{') {
          let depth = 1
          let k = j + 2
          let expr = ''
          while (k < n && depth > 0) {
            if (src[k] === '{') depth++
            else if (src[k] === '}') depth--
            if (depth > 0) expr += src[k]
            k++
          }
          s += `\u0001${expr.trim()}\u0002`
          j = k
        } else s += src[j++]
      }
      push('tpl', s)
      i = j + 1
      continue
    }
    if (/[A-Za-z_$]/.test(c)) {
      let j = i
      while (j < n && /[\w$]/.test(src[j])) j++
      push('id', src.slice(i, j))
      i = j
      continue
    }
    if (/[0-9]/.test(c)) {
      let j = i
      while (j < n && /[\w.]/.test(src[j])) j++
      push('num', src.slice(i, j))
      i = j
      continue
    }
    const three = src.slice(i, i + 3)
    const two = src.slice(i, i + 2)
    if (three === '...') {
      push('p', three)
      i += 3
    } else if (['=>', '?.', '??', '==', '!=', '<=', '>=', '&&', '||'].includes(two)) {
      push('p', two)
      i += 2
    } else {
      push('p', c)
      i++
    }
  }
  push('eof', '')
  return toks
}

// ------------------------------------------------------------------ type parser
const ANY = {}
class P {
  constructor(toks) {
    this.t = toks
    this.i = 0
  }
  peek(o = 0) {
    return this.t[Math.min(this.i + o, this.t.length - 1)]
  }
  is(v, o = 0) {
    const k = this.peek(o)
    return k.t !== 'str' && k.t !== 'tpl' && k.v === v
  }
  eat(v) {
    if (this.is(v)) {
      this.i++
      return true
    }
    return false
  }
  expect(v) {
    if (!this.eat(v)) throw new Error(`expected ${v} got ${this.peek().v} @${this.i}`)
  }
  skipBalanced(open, close) {
    let depth = 0
    do {
      const k = this.t[this.i++]
      if (k.t === 'eof') return
      if (k.t === 'p' && k.v === open) depth++
      else if (k.t === 'p' && k.v === close) depth--
    } while (depth > 0)
  }
  // type := ['|'|'&'] union ; conditional `A extends B ? C : D` → anything
  type() {
    const t = this.union()
    if (this.is('extends') && !this.peek().nl) {
      this.i++
      this.union()
      this.expect('?')
      this.type()
      this.expect(':')
      this.type()
      return ANY
    }
    return t
  }
  union() {
    this.eat('|')
    const parts = [this.inter()]
    while (this.is('|')) {
      this.i++
      parts.push(this.inter())
    }
    return parts.length === 1 ? parts[0] : { anyOf: parts }
  }
  inter() {
    this.eat('&')
    const parts = [this.postfix()]
    while (this.is('&')) {
      this.i++
      parts.push(this.postfix())
    }
    return parts.length === 1 ? parts[0] : { allOf: parts }
  }
  postfix() {
    let t = this.primary()
    while (this.is('[') && !this.peek().nl) {
      if (this.is(']', 1)) {
        this.i += 2
        t = { type: 'array', items: t }
      } else {
        this.skipBalanced('[', ']') // indexed access T[K] → anything
        t = ANY
      }
    }
    return t
  }
  primary() {
    const k = this.peek()
    if (k.t === 'str') {
      this.i++
      return { const: k.v }
    }
    if (k.t === 'tpl') {
      this.i++
      return { type: 'string' }
    }
    if (k.t === 'num') {
      this.i++
      return { const: Number(k.v) }
    }
    if (this.is('-') && this.peek(1).t === 'num') {
      this.i += 2
      return { const: -Number(this.t[this.i - 1].v) }
    }
    if (this.is('(')) {
      // Parenthesized type or function type `(args) => R`.
      const save = this.i
      this.skipBalanced('(', ')')
      if (this.is('=>')) {
        this.i++
        this.type()
        return ANY
      }
      this.i = save + 1
      const t = this.type()
      this.expect(')')
      return t
    }
    if (this.is('{')) return this.objectType()
    if (this.is('[')) return this.tupleType()
    if (this.is('new')) {
      this.i++
      this.skipBalanced('(', ')')
      this.expect('=>')
      this.type()
      return ANY
    }
    if (this.is('<')) {
      // generic function type `<T>(…) => R`
      this.skipBalanced('<', '>')
      return this.primary()
    }
    if (this.is('typeof')) {
      this.i++
      this.qualified()
      return { $typeof: true }
    }
    if (this.is('keyof')) {
      this.i++
      this.postfix()
      return { type: 'string' }
    }
    if (this.is('readonly') || this.is('unique') || this.is('infer') || this.is('asserts')) {
      this.i++
      return this.postfix()
    }
    if (k.t === 'id') {
      const name = this.qualified()
      let args = []
      if (this.is('<') && !this.peek().nl) {
        this.i++
        args.push(this.type())
        while (this.eat(',')) args.push(this.type())
        this.expect('>')
      }
      return ref(name, args)
    }
    throw new Error(`unexpected ${k.t} ${k.v} @${this.i}`)
  }
  qualified() {
    let name = this.t[this.i++].v
    while (this.is('.') && this.peek(1).t === 'id') {
      this.i++
      name += '.' + this.t[this.i++].v
    }
    return name
  }
  tupleType() {
    this.expect('[')
    const items = []
    while (!this.is(']')) {
      this.eat('...')
      if (this.peek().t === 'id' && (this.is(':', 1) || (this.is('?', 1) && this.is(':', 2)))) {
        this.i++
        this.eat('?')
        this.expect(':')
      }
      let t = this.type()
      if (this.eat('?')) t = { anyOf: [t, { type: 'null' }] }
      items.push(t)
      if (!this.eat(',')) break
    }
    this.expect(']')
    return { type: 'array', items: items.length ? { anyOf: items } : ANY }
  }
  objectType() {
    this.expect('{')
    const props = {}
    const required = []
    let extra = true
    while (!this.is('}')) {
      if (this.peek().t === 'eof') throw new Error('eof in object type')
      this.eat('readonly')
      if (this.is('-') || this.is('+')) {
        this.i++
        this.eat('readonly')
      }
      if (this.is('[')) {
        // index signature `[k: string]: T` or mapped `[K in X]: T`
        const save = this.i
        this.i++
        const isMapped = this.peek().t === 'id' && this.is('in', 1)
        this.i = save
        this.skipBalanced('[', ']')
        this.eat('?')
        if (this.is('-') || this.is('+')) {
          this.i++
          this.expect('?')
        }
        this.expect(':')
        const v = this.type()
        extra = isMapped || extra === true ? v : { anyOf: [extra, v] }
        this.sep()
        continue
      }
      const k = this.peek()
      let name
      if (k.t === 'id' || k.t === 'str' || k.t === 'num') {
        name = k.v
        this.i++
      } else throw new Error(`bad member ${k.v} @${this.i}`)
      const optional = this.eat('?')
      if (this.is('(') || this.is('<')) {
        // method signature
        if (this.is('<')) this.skipBalanced('<', '>')
        this.skipBalanced('(', ')')
        if (this.eat(':')) this.type()
        this.sep()
        continue
      }
      this.expect(':')
      props[name] = this.type()
      if (!optional) required.push(name)
      this.sep()
    }
    this.expect('}')
    const s = { type: 'object', properties: props }
    if (required.length) s.required = required
    if (extra !== true) s.additionalProperties = extra
    return s
  }
  sep() {
    if (!this.eat(';')) this.eat(',')
  }
}

const BUILTIN_ANY = new Set(['unknown', 'any', 'object', 'Object', 'never', 'void', 'Date', 'Map', 'Set', 'Function', 'Error', 'Blob', 'File', 'Response', 'Uint8Array', 'ArrayBuffer', 'URL', 'RegExp', 'AbortSignal'])
function ref(name, args) {
  switch (name) {
    case 'string':
      return { type: 'string' }
    case 'number':
    case 'bigint':
      return { type: 'number' }
    case 'boolean':
      return { type: 'boolean' }
    case 'true':
      return { const: true }
    case 'false':
      return { const: false }
    case 'null':
      return { type: 'null' }
    case 'undefined':
      return { $undefined: true }
    case 'Array':
    case 'ReadonlyArray':
      return { type: 'array', items: args[0] ?? ANY }
    case 'Record':
      return { type: 'object', additionalProperties: args[1] ?? ANY }
    case 'Partial':
      return { $partial: args[0] }
    case 'Required':
    case 'Readonly':
    case 'NonNullable':
    case 'Promise':
    case 'Awaited':
    case 'Exclude':
    case 'Extract':
      return args[0] ?? ANY
    case 'Pick':
      return { $pick: args[0], keys: litKeys(args[1]) }
    case 'Omit':
      return { $omit: args[0], keys: litKeys(args[1]) }
    case 'ReturnType':
    case 'Parameters':
    case 'InstanceType':
      return ANY
  }
  if (BUILTIN_ANY.has(name)) return ANY
  return { $ref: name }
}
function litKeys(s) {
  if (!s) return []
  if ('const' in s) return [s.const]
  if (s.anyOf) return s.anyOf.flatMap(litKeys)
  return []
}

// ------------------------------------------------------------------ declarations
function declarations(file, src) {
  const toks = tokenize(src)
  const p = new P(toks)
  const out = []
  while (p.peek().t !== 'eof') {
    const k = p.peek()
    const atTop = k.t === 'id'
    if (atTop && (k.v === 'type' || k.v === 'interface') && p.peek(1).t === 'id' && (p.peek(2).v === '=' || p.peek(2).v === '<' || p.peek(2).v === '{' || p.peek(2).v === 'extends')) {
      const kind = k.v
      p.i++
      const name = p.t[p.i++].v
      if (p.is('<')) p.skipBalanced('<', '>')
      const start = p.i
      try {
        if (kind === 'type') {
          p.expect('=')
          out.push({ name, file, schema: p.type() })
        } else {
          const bases = []
          if (p.eat('extends')) {
            bases.push(p.type())
            while (p.eat(',')) bases.push(p.type())
          }
          const body = p.objectType()
          out.push({ name, file, schema: bases.length ? { allOf: [...bases, body] } : body })
        }
      } catch (e) {
        out.push({ name, file, schema: ANY, error: String(e.message || e) })
        p.i = start + 1
      }
      continue
    }
    p.i++
  }
  return { toks, decls: out }
}

// ------------------------------------------------------------------ files
function walk(dir, acc = []) {
  for (const e of fs.readdirSync(dir, { withFileTypes: true })) {
    const p = path.join(dir, e.name)
    if (e.isDirectory()) walk(p, acc)
    else if (/\.(ts|tsx)$/.test(e.name) && !/\.(test|spec)\.tsx?$/.test(e.name) && !e.name.endsWith('.d.ts')) acc.push(p)
  }
  return acc
}
const files = walk(WEB_SRC).sort()
const parseErrors = []
const fileToks = {}
const fileDecls = {} // rel -> { Name: schema }
const fileImports = {} // rel -> { LocalName: { from: rel, name: ImportedName } }
function resolveModule(fromRel, spec) {
  let base
  if (spec.startsWith('@/')) base = path.join(WEB_SRC, spec.slice(2))
  else if (spec.startsWith('.')) base = path.resolve(WEB_SRC, path.dirname(fromRel), spec)
  else return null
  for (const c of [base, `${base}.ts`, `${base}.tsx`, path.join(base, 'index.ts'), path.join(base, 'index.tsx')]) {
    if (fs.existsSync(c) && fs.statSync(c).isFile()) return path.relative(WEB_SRC, c)
  }
  return null
}
function imports(rel, toks) {
  const out = {}
  for (let i = 0; i < toks.length; i++) {
    if (toks[i].v !== 'import' || toks[i].t !== 'id') continue
    let j = i + 1
    if (toks[j].v === 'type') j++
    if (toks[j].v !== '{') continue
    const names = []
    j++
    while (j < toks.length && toks[j].v !== '}') {
      if (toks[j].v === 'type') j++
      const orig = toks[j].v
      let local = orig
      if (toks[j + 1]?.v === 'as') {
        local = toks[j + 2].v
        j += 2
      }
      names.push([local, orig])
      j++
      if (toks[j]?.v === ',') j++
    }
    if (toks[j + 1]?.v !== 'from' || toks[j + 2]?.t !== 'str') continue
    const from = resolveModule(rel, toks[j + 2].v)
    if (!from) continue
    for (const [local, orig] of names) out[local] = { from, name: orig }
  }
  return out
}
for (const f of files) {
  const rel = path.relative(WEB_SRC, f)
  const { toks, decls } = declarations(rel, fs.readFileSync(f, 'utf8'))
  fileToks[rel] = toks
  fileImports[rel] = imports(rel, toks)
  fileDecls[rel] = {}
  for (const d of decls) {
    if (d.error) parseErrors.push(`${rel}: ${d.name}: ${d.error}`)
    fileDecls[rel][d.name] = d.schema
  }
}
// Def keys: the bare name when only one file declares it, else `Name@file`.
const declaredIn = {}
for (const [rel, ds] of Object.entries(fileDecls)) for (const n of Object.keys(ds)) (declaredIn[n] ||= []).push(rel)
const collisions = Object.fromEntries(Object.entries(declaredIn).filter(([, fs_]) => fs_.length > 1))
const keyOf = (name, rel) => (declaredIn[name]?.length > 1 ? `${name}@${rel}` : name)
/** The def key `name` means inside `rel`: own declaration, then its import, then a unique global. */
function resolveName(name, rel, depth = 0) {
  if (depth > 8) return null
  if (fileDecls[rel]?.[name]) return keyOf(name, rel)
  const imp = fileImports[rel]?.[name]
  if (imp) return resolveName(imp.name, imp.from, depth + 1)
  const where = declaredIn[name]
  if (where?.length === 1) return name
  if (where?.length > 1) {
    const shared = where.filter((w) => w.startsWith('types/'))
    if (shared.length === 1) return keyOf(name, shared[0])
  }
  return null
}
function bindRefs(s, rel) {
  if (!s || typeof s !== 'object') return s
  if (Array.isArray(s)) return s.map((x) => bindRefs(x, rel))
  const out = {}
  for (const [k, v] of Object.entries(s)) {
    if (k === '$ref') out.$ref = resolveName(v, rel) ?? `?${v}`
    else if (k === 'properties') out.properties = Object.fromEntries(Object.entries(v).map(([pk, pv]) => [pk, bindRefs(pv, rel)]))
    else out[k] = bindRefs(v, rel)
  }
  return out
}
const defs = {}
for (const [rel, ds] of Object.entries(fileDecls)) for (const [n, s] of Object.entries(ds)) defs[keyOf(n, rel)] = bindRefs(s, rel)

// ------------------------------------------------------------------ finalize ($partial / $pick / $omit / undefined)
function deref(s, seen = new Set()) {
  if (s && s.$ref && defs[s.$ref] && !seen.has(s.$ref)) {
    seen.add(s.$ref)
    return deref(defs[s.$ref], seen)
  }
  return s
}
function mapObject(s, f, depth = 0) {
  if (depth > 20) return ANY
  s = deref(finalize(s))
  if (s.allOf) return { allOf: s.allOf.map((x) => mapObject(x, f, depth + 1)) }
  if (s.anyOf) return { anyOf: s.anyOf.map((x) => mapObject(x, f, depth + 1)) }
  if (s.type === 'object') return f(s)
  return s
}
function finalize(s) {
  if (!s || typeof s !== 'object') return s
  if (Array.isArray(s)) return s.map(finalize)
  if (s.$partial) return mapObject(s.$partial, (o) => ({ ...o, required: undefined }))
  if (s.$pick) return mapObject(s.$pick, (o) => pickProps(o, s.keys, true))
  if (s.$omit) return mapObject(s.$omit, (o) => pickProps(o, s.keys, false))
  if (s.$typeof) return ANY
  const out = {}
  for (const [k, v] of Object.entries(s)) {
    if (v === undefined) continue
    out[k] = k === 'properties' ? Object.fromEntries(Object.entries(v).map(([pk, pv]) => [pk, finalize(pv)])) : finalize(v)
  }
  // `x?: T | undefined` / `x: T | undefined` → not required; undefined itself carries no JSON.
  if (out.anyOf) {
    const kept = out.anyOf.filter((x) => !x.$undefined)
    if (kept.length !== out.anyOf.length) {
      out.$optional = true
      out.anyOf = kept
      if (kept.length === 1 && Object.keys(out).length === 2) return { ...kept[0], $optional: true }
    }
  }
  if (out.$undefined) return { type: 'null', $optional: true }
  if (out.properties) {
    const req = (out.required || []).filter((r) => !out.properties[r]?.$optional)
    if (req.length) out.required = req
    else delete out.required
  }
  return out
}
function pickProps(o, keys, keep) {
  const props = {}
  for (const [k, v] of Object.entries(o.properties || {})) if (keys.includes(k) === keep) props[k] = v
  const required = (o.required || []).filter((r) => r in props)
  return { ...o, properties: props, required: required.length ? required : undefined }
}
for (const k of Object.keys(defs)) defs[k] = finalize(defs[k])
const unresolved = new Set()
;(function scan(s) {
  if (!s || typeof s !== 'object') return
  if (Array.isArray(s)) return s.forEach(scan)
  if (s.$ref && !defs[s.$ref]) unresolved.add(s.$ref.replace(/^\?/, ''))
  Object.values(s).forEach(scan)
})(defs)
function clean(s) {
  if (!s || typeof s !== 'object') return s
  if (Array.isArray(s)) return s.map(clean)
  if (s.$ref && !defs[s.$ref]) return ANY
  const out = {}
  for (const [k, v] of Object.entries(s)) {
    if (k === '$optional') continue
    out[k] = k === 'properties' ? Object.fromEntries(Object.entries(v).map(([pk, pv]) => [pk, clean(pv)])) : clean(v)
  }
  return out
}
for (const k of Object.keys(defs)) defs[k] = clean(defs[k])

// ------------------------------------------------------------------ route table
const inventory = JSON.parse(fs.readFileSync(INVENTORY, 'utf8'))
const kept = inventory.filter((e) => e.scope === 'keep').map((e) => [e.method, e.path])
kept.push(['PATCH', '/api/panel/pools/:id'], ['DELETE', '/api/panel/pools/:id'], ['GET', '/api/panel/jev-intercept/health'], ['GET', '/admin/vms/:id'])
const PH = '\u0001'
function resolveRoute(method, raw) {
  const p = raw.split('?')[0].split('#')[0]
  const segs = p.split('/')
  let best = null
  for (const [m, pat] of kept) {
    if (m !== method) continue
    const ps = pat.split('/')
    if (ps.length !== segs.length) continue
    let ok = true
    let params = 0
    for (let i = 0; i < ps.length && ok; i++) {
      const isParam = ps[i].startsWith(':')
      if (segs[i].includes(PH)) ok = isParam && segs[i].startsWith(PH) && segs[i].endsWith('\u0002')
      else ok = isParam ? segs[i] !== '' : ps[i] === segs[i]
      if (isParam) params++
    }
    if (ok && (!best || params < best.params)) best = { pat, params }
  }
  return best?.pat ?? null
}

// Same-file string constants (`const ROOT = '/api/panel/gemini'`, templates allowed).
function constants(toks) {
  const out = {}
  for (let i = 0; i < toks.length - 3; i++) {
    if ((toks[i].v === 'const' || toks[i].v === 'let') && toks[i + 1].t === 'id' && toks[i + 2].v === '=' && (toks[i + 3].t === 'str' || toks[i + 3].t === 'tpl')) {
      out[toks[i + 1].v] = toks[i + 3].v
    }
  }
  return out
}
function expand(text, consts, depth = 0) {
  return text.replace(/\u0001([^\u0002]*)\u0002/g, (m, expr) => {
    if (depth < 3 && /^[A-Za-z_$][\w$]*$/.test(expr) && consts[expr] != null) return expand(consts[expr], consts, depth + 1)
    return m
  })
}

const routes = []
const untyped = []
for (const [rel, toks] of Object.entries(fileToks)) {
  const consts = constants(toks)
  for (let i = 0; i < toks.length; i++) {
    const k = toks[i]
    if (k.t !== 'id' || !['api', 'cragDeviceApi'].includes(k.v) || toks[i + 1]?.v !== '<') continue
    if (toks[i - 1]?.v === 'function' || toks[i - 1]?.v === '.') continue
    const p = new P(toks)
    p.i = i + 2
    let T
    let typeText
    try {
      const s = p.i
      T = p.type()
      typeText = toks.slice(s, p.i).map((x) => (x.t === 'str' ? `'${x.v}'` : x.v)).join(' ')
      p.expect('>')
      p.expect('(')
    } catch {
      continue
    }
    const arg = toks[p.i]
    let raw = null
    if (arg.t === 'str' || arg.t === 'tpl') raw = arg.v
    else if (arg.t === 'id' && consts[arg.v] != null) raw = consts[arg.v]
    // A string concatenation / ternary picks its first literal (`opts?.refresh ? '/a?x' : '/a'`).
    if (arg.t === 'id' && raw == null) {
      for (let j = p.i; j < p.i + 12 && toks[j].v !== ',' && toks[j].v !== ')'; j++) {
        if (toks[j].t === 'str' || toks[j].t === 'tpl') {
          raw = toks[j].v
          break
        }
      }
    }
    if (raw == null) continue
    raw = expand(raw, consts)
    if (k.v === 'cragDeviceApi') raw = '/api/panel/crag-shop/device' + raw
    // Method: `method: 'X'` inside this call's parentheses.
    let method = 'GET'
    const callStart = p.i - 1
    p.i = callStart
    const close = (() => {
      let depth = 0
      for (let j = callStart; j < toks.length; j++) {
        if (toks[j].t === 'p' && toks[j].v === '(') depth++
        else if (toks[j].t === 'p' && toks[j].v === ')' && --depth === 0) return j
      }
      return toks.length - 1
    })()
    for (let j = callStart; j < close; j++) {
      if (toks[j].v === 'method' && toks[j + 1]?.v === ':' && toks[j + 2]?.t === 'str') method = toks[j + 2].v.toUpperCase()
      // features/cluster/queries.ts `jsonBody(body)` = `{ method: 'POST', body }`.
      if (toks[j].t === 'id' && toks[j].v === 'jsonBody' && toks[j + 1]?.v === '(') method = 'POST'
    }
    const pat = resolveRoute(method, raw)
    if (!pat) continue
    const schema = clean(finalize(bindRefs(T, rel)))
    if (Object.keys(schema).length === 0) {
      untyped.push(`${method} ${pat} (${rel}: api<${typeText}>)`)
      continue
    }
    routes.push({ method, path: pat, type: typeText, from: rel, schema })
  }
}
// Inventory fallback for routes without a typed call site.
const typed = new Set(routes.map((r) => `${r.method} ${r.path}`))
for (const e of inventory) {
  if (e.scope !== 'keep' || !e.response_type || e.response_type === 'inline') continue
  if (typed.has(`${e.method} ${e.path}`)) continue
  const text = e.response_type.replace(/[（(][^）)]*[）)]\s*$/, '').replace(/\s*类\s*$/, '').trim()
  try {
    const p = new P(tokenize(text))
    // Resolve names from the first frontend file the inventory lists (`src/…`), else globally.
    const user = (e.frontend_users || []).map((u) => String(u).split(' ')[0].replace(/^src\//, '')).find((u) => fileDecls[u])
    const t = clean(finalize(bindRefs(p.type(), user || '')))
    if (p.peek().t !== 'eof' || Object.keys(t).length === 0) continue
    routes.push({ method: e.method, path: e.path, type: text, from: 'inventory response_type', schema: t })
  } catch {}
}
routes.sort((a, b) => (a.path + a.method + a.from).localeCompare(b.path + b.method + b.from))

// Keep only the types the route schemas reach.
const reach = new Set()
;(function mark(s) {
  if (!s || typeof s !== 'object') return
  if (Array.isArray(s)) return s.forEach(mark)
  if (s.$ref && defs[s.$ref] && !reach.has(s.$ref)) {
    reach.add(s.$ref)
    mark(defs[s.$ref])
  }
  Object.values(s).forEach(mark)
})(routes.map((r) => r.schema))
const reachable = Object.fromEntries([...reach].sort().map((k) => [k, defs[k]]))

const out = {
  generator: 'tools/ts_schema.mjs',
  note: 'Frontend response types (web/src, non-test) as JSON Schema; `routes[].schema` is the value api() returns (body.data when the key is present, even null).',
  defs: reachable,
  routes,
  untyped_call_sites: untyped.sort(),
  // Names not declared in web/src (React / library types); they validate as "anything".
  unresolved_names: [...unresolved].sort(),
  parse_errors: parseErrors,
}
fs.writeFileSync(OUT, `${JSON.stringify(out)}\n`)
console.error(`ts_schema: ${Object.keys(defs).length} types (${reach.size} reachable, ${Object.keys(collisions).length} names declared in several files, resolved per file), ${routes.length} route/type pairs on ${new Set(routes.map((r) => r.method + ' ' + r.path)).size} routes, ${untyped.length} untyped call sites, ${unresolved.size} unresolved names, ${parseErrors.length} parse errors`)
