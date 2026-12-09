#!/usr/bin/env node
/**
 * Read-only slot inventory: orphaned resources and dead slots, no writes.
 *
 *   node scripts/slot-inventory.mjs [--root=/opt/vm2api] [--json] [--out=report.json]
 *        [--panel-url=http://host:8787] [--no-docker] [--sample=5]
 *
 * Reads, never writes:
 * - slot records `vms/*.json` and slot directories;
 * - the database in a READ ONLY transaction (PostgreSQL) or opened readOnly (SQLite);
 * - `docker ps -a` / `docker images` on this host and on every node socket under
 *   `data/cluster/<node>/docker.sock`;
 * - CRAG intent files (only vm ids and flags are kept, never permits or keys);
 * - `GET /api/panel/gemini` when --panel-url and VM2API_API_KEY are given.
 *
 * Self-contained on purpose: besides the pure check module it only imports node
 * builtins and resolves `pg` from the project root, so it can run inside the
 * production container against whatever version that container runs.
 */
import { execFile } from 'node:child_process'
import fs from 'node:fs'
import { createRequire } from 'node:module'
import path from 'node:path'
import { promisify } from 'node:util'
import { buildInventory, renderInventoryMarkdown } from '../src/lib/vm/slot-inventory.mjs'

const run = promisify(execFile)

function parseArgs(argv) {
  const out = { flags: new Set(), values: {} }
  for (const a of argv) {
    const m = /^--([^=]+)(?:=(.*))?$/.exec(a)
    if (!m) continue
    if (m[2] === undefined) out.flags.add(m[1])
    else out.values[m[1]] = m[2]
  }
  return out
}

const RESERVED = new Set(['active'])

export function readSlotFiles(root) {
  const dir = path.join(root, 'vms')
  let names = []
  try {
    names = fs.readdirSync(dir, { withFileTypes: true })
  } catch {
    return { vms: [], vmDirs: [], chatFiles: [], errors: [`cannot read ${dir}`] }
  }
  const vms = []
  const vmDirs = []
  const chatFiles = []
  const errors = []
  for (const ent of names) {
    if (ent.name.startsWith('.')) continue
    if (ent.isDirectory()) {
      vmDirs.push(ent.name)
      continue
    }
    if (!ent.name.endsWith('.json')) continue
    const base = ent.name.slice(0, -5)
    if (RESERVED.has(base)) continue
    if (base.endsWith('-chat')) {
      chatFiles.push(base.slice(0, -5))
      continue
    }
    try {
      const vm = JSON.parse(fs.readFileSync(path.join(dir, ent.name), 'utf8'))
      if (vm && typeof vm === 'object' && (vm.id || base)) vms.push({ ...vm, id: vm.id || base })
    } catch (e) {
      errors.push(`${ent.name}: ${e.message}`)
    }
  }
  let active = null
  try {
    active = JSON.parse(fs.readFileSync(path.join(dir, 'active.json'), 'utf8'))?.active_vm ?? null
  } catch {}
  return { vms, vmDirs, chatFiles, active, errors }
}

const TABLES = {
  vms: 'SELECT id, status, email FROM vms',
  vm_pools: 'SELECT id, name, enabled FROM vm_pools',
  vm_pool_members: 'SELECT pool_id, vm_id FROM vm_pool_members',
  scheduler_pools: 'SELECT id, name, enabled FROM scheduler_pools',
  scheduler_pool_members: 'SELECT pool_id, node_type, node_id FROM scheduler_pool_members',
  scheduler_node_penalties: 'SELECT node_type, node_id FROM scheduler_node_penalties',
  scheduler_sticky_bindings: 'SELECT node_type, node_id FROM scheduler_sticky_bindings',
  sticky_sessions: 'SELECT vm_id FROM sticky_sessions',
  accounts: 'SELECT id, vm_id, last_used_at FROM accounts',
  account_runtime: 'SELECT account_id, vm_id FROM account_runtime',
  slot_identities: 'SELECT slot_id, raw_id, provider, slot_code, active FROM slot_identities',
  api_key_pool_bindings: 'SELECT pool_id FROM api_key_pool_bindings',
  proxies: 'SELECT id, bound_vm_id, enabled, status, owner_user_id, geo_ip, label, deleted_at FROM proxies',
}
const SETTINGS_SQL =
  "SELECT key, value FROM settings WHERE key IN ('afo_supplier_tags','gemini_slot_prefs','active_vm') OR key LIKE 'vm_test_schedule:%'"

async function withDb(root, fn) {
  const driver = String(process.env.VM2API_DB_DRIVER || '').toLowerCase()
  if ((driver === 'postgres' || driver === 'pg') && process.env.DATABASE_URL) {
    const require = createRequire(path.join(root, 'package.json'))
    const { Client } = require('pg')
    const client = new Client({ connectionString: process.env.DATABASE_URL })
    await client.connect()
    try {
      await client.query('BEGIN READ ONLY')
      return await fn(async (sql) => (await client.query(sql)).rows)
    } finally {
      await client.query('ROLLBACK').catch(() => {})
      await client.end().catch(() => {})
    }
  }
  const file = process.env.VM2API_DB_PATH || path.join(root, 'data', 'kin.db')
  if (!fs.existsSync(file)) return null
  const { DatabaseSync } = await import('node:sqlite')
  const db = new DatabaseSync(file, { readOnly: true })
  try {
    return await fn(async (sql) => db.prepare(sql).all())
  } finally {
    db.close()
  }
}

export async function readDb(root) {
  return withDb(root, async (query) => {
    const out = { errors: {} }
    for (const [name, sql] of Object.entries(TABLES)) {
      try {
        out[name] = await query(sql)
      } catch (e) {
        out[name] = []
        out.errors[name] = e.message
      }
    }
    try {
      out.settings = Object.fromEntries((await query(SETTINGS_SQL)).map((r) => [r.key, r.value]))
    } catch (e) {
      out.settings = {}
      out.errors.settings = e.message
    }
    return out
  })
}

const parseJson = (v, fallback) => {
  if (v == null) return fallback
  if (typeof v === 'object') return v
  try {
    return JSON.parse(v)
  } catch {
    return fallback
  }
}

function parseLabels(s) {
  const out = {}
  for (const part of String(s || '').split(',')) {
    const i = part.indexOf('=')
    if (i > 0) out[part.slice(0, i)] = part.slice(i + 1)
  }
  return out
}

async function dockerJson(args, host) {
  const full = host ? ['-H', host, ...args] : args
  const { stdout } = await run('docker', full, { timeout: 60_000, maxBuffer: 64 * 1024 * 1024 })
  return stdout
    .split('\n')
    .filter((l) => l.trim())
    .map((l) => JSON.parse(l))
}

export async function readHosts(root) {
  const targets = [{ id: 'local', host: null }]
  const clusterDir = path.join(root, 'data', 'cluster')
  try {
    for (const ent of fs.readdirSync(clusterDir, { withFileTypes: true })) {
      if (!ent.isDirectory()) continue
      const sock = path.join(clusterDir, ent.name, 'docker.sock')
      if (fs.existsSync(sock)) targets.push({ id: ent.name, host: `unix://${sock}` })
    }
  } catch {}
  const hosts = []
  for (const t of targets) {
    try {
      const containers = (await dockerJson(['ps', '-a', '--no-trunc', '--format', '{{json .}}'], t.host)).map((c) => ({
        name: c.Names,
        id: c.ID,
        image: c.Image,
        state: c.State,
        status: c.Status,
        labels: parseLabels(c.Labels),
      }))
      const images = (await dockerJson(['images', '--no-trunc', '--format', '{{json .}}'], t.host)).map((i) => ({
        id: i.ID,
        repository: i.Repository,
        tag: i.Tag,
        size: i.Size,
        created: i.CreatedAt,
      }))
      hosts.push({ id: t.id, containers, images })
    } catch (e) {
      hosts.push({
        id: t.id,
        error: String(e.message || e)
          .split('\n')[0]
          .slice(0, 200),
      })
    }
  }
  return hosts
}

function readCragScope(base) {
  if (!fs.existsSync(base)) return null
  const read = (p) => {
    try {
      return JSON.parse(fs.readFileSync(p, 'utf8'))
    } catch {
      return null
    }
  }
  const roster = read(path.join(base, 'private', 'roster.json'))
  const deferredRaw = read(path.join(base, 'private', 'deleted-slots.json'))
  const deferred = Array.isArray(deferredRaw)
    ? deferredRaw
    : Array.isArray(deferredRaw?.entries)
      ? deferredRaw.entries
      : []
  return {
    roster_intent: roster
      ? {
          vm_id: roster.vm_id || null,
          action: roster.action || null,
          proven: roster.proven ?? null,
          reclaim: roster.reclaim ?? null,
        }
      : null,
    redeem_intent: fs.existsSync(path.join(base, 'private', 'redeem.json')),
    sync_pending: fs.existsSync(path.join(base, 'public', 'sync-pending')),
    deferred_releases: deferred.map((d) => ({
      vm_id: d?.vm_id || null,
      proven: d?.proven ?? null,
      at: d?.at || d?.deleted_at || null,
    })),
  }
}

export function readCrag(root) {
  const data = path.join(root, 'data')
  return {
    claude: readCragScope(path.join(data, 'crag-subscription')),
    gemini: readCragScope(path.join(data, 'crag-gemini-subscription')),
  }
}

async function readGemini(panelUrl, key) {
  if (!panelUrl || !key) return null
  const res = await fetch(new URL('/api/panel/gemini', panelUrl), {
    headers: { authorization: `Bearer ${key}` },
    signal: AbortSignal.timeout(90_000),
  })
  const body = await res.json()
  if (!res.ok || body?.ok === false) throw new Error(`GET /api/panel/gemini → ${res.status}`)
  return body?.data?.environments || []
}

export async function collectSnapshot({ root, panelUrl, apiKey, docker = true }) {
  const files = readSlotFiles(root)
  const db = await readDb(root).catch((e) => ({ fatal: e.message }))
  const errors = { files: files.errors }
  const snap = { vms: files.vms, vmDirs: files.vmDirs, chatFiles: files.chatFiles, errors }
  if (db && !db.fatal) {
    snap.db = db
    snap.proxies = db.proxies
    const st = db.settings || {}
    snap.supplierTags = parseJson(st.afo_supplier_tags, {})
    snap.testSchedules = Object.keys(st)
      .filter((k) => k.startsWith('vm_test_schedule:'))
      .map((k) => k.slice('vm_test_schedule:'.length))
    snap.activeVm = { file: files.active, settings: parseJson(st.active_vm, null) }
    const prefs = parseJson(st.gemini_slot_prefs, {})
    snap.gemini = { prefs: prefs && typeof prefs === 'object' ? prefs : {} }
    if (Object.keys(db.errors).length) errors.db = db.errors
  } else {
    snap.activeVm = { file: files.active }
    errors.db = db?.fatal || 'no database'
  }
  snap.crag = readCrag(root)
  if (docker) snap.hosts = await readHosts(root)
  try {
    const envs = await readGemini(panelUrl, apiKey)
    if (envs) snap.gemini = { ...(snap.gemini || {}), environments: envs }
  } catch (e) {
    errors.gemini = e.message
  }
  return snap
}

async function main() {
  const { flags, values } = parseArgs(process.argv.slice(2))
  const root = path.resolve(values.root || process.env.VM2API_PROJECT_ROOT || process.cwd())
  const snap = await collectSnapshot({
    root,
    panelUrl: values['panel-url'] || process.env.INVENTORY_PANEL_URL || null,
    apiKey: process.env.VM2API_API_KEY || null,
    docker: !flags.has('no-docker'),
  })
  const report = buildInventory(snap)
  report.root = root
  report.collect_errors = snap.errors
  if (values.out) fs.writeFileSync(values.out, JSON.stringify(report, null, 2), { mode: 0o600 })
  if (flags.has('json')) process.stdout.write(JSON.stringify(report, null, 2) + '\n')
  else process.stdout.write(renderInventoryMarkdown(report, { sample: Number(values.sample) || 5 }) + '\n')
}

if (import.meta.url === `file://${process.argv[1]}`) {
  main().catch((e) => {
    console.error(e?.stack || e)
    process.exit(1)
  })
}
