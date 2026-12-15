#!/usr/bin/env node
/**
 * Read-only slot inventory: orphaned resources and dead slots, no writes.
 *
 *   node scripts/slot-inventory.mjs [--root=/opt/vm2api] [--data-dir=<dir>] [--json] [--out=report.json]
 *        [--no-docker] [--no-gemini] [--sample=5]
 *
 * Reads, never writes:
 * - slot records `vms/*.json` and slot directories;
 * - PostgreSQL (same connection settings as the server) in one READ ONLY transaction,
 *   each table behind its own savepoint so one failed read cannot blank the others;
 * - the Docker API container and image lists (GET only) on this host and on every node socket under
 *   `<cluster socket dir>/<node>/docker.sock`; the egress residue scan (`docker network
 *   ls/inspect`, `iptables -S`, `ip link`), all listing only;
 * - CRAG intent files (only vm ids and flags are kept, never permits or keys);
 * - the Gemini host's environment list (`list` on its socket: no seat reconcile).
 */
import fs from 'node:fs'
import path from 'node:path'
import { parseArgs } from 'node:util'
import pg from 'pg'
import { dockerJson, localDocker } from '../node/src/lib/cluster/docker-remote.mjs'
import { resolveDbDriver, resolvePgConfig } from '../node/src/lib/db/pg/config.mjs'
import { callGeminiHostOp } from '../node/src/lib/gemini/host-client.mjs'
import { readJsonSafe } from '../node/src/lib/identity/vm-identity.mjs'
import { OS_CATALOG, OS_REGISTRY } from '../node/src/lib/vm/os-catalog.mjs'
import { maintenanceExecutors } from '../node/src/lib/vm/egress-maintenance.mjs'
import { residueItems, scanResidue } from '../node/src/lib/vm/egress-residue.mjs'
import { buildInventory, renderInventoryMarkdown } from '../node/src/lib/vm/slot-inventory.mjs'
import { isReservedVmId, listVmRecordFiles } from '../node/src/lib/vm/vm-file.mjs'

/** Runtime data dirs the way the server resolves them (config paths.data / CRAG subscription). */
export function resolveDirs(root, { dataDir = null, env = process.env } = {}) {
  const data = dataDir || env.KIN_DATA_DIR || path.join(root, 'data')
  return {
    data,
    // CRAG subscription files ignore the panel's data dir (crag-subscription-paths.mjs).
    crag: env.KIN_DATA_DIR || path.join(root, 'src', 'data'),
    clusterSockets: env.VM2API_CLUSTER_SOCKET_DIR || path.join(data, 'cluster'),
  }
}

export function readSlotFiles(root) {
  const dir = path.join(root, 'vms')
  let entries
  try {
    entries = fs.readdirSync(dir, { withFileTypes: true })
  } catch {
    return { vms: null, vmDirs: null, chatFiles: [], errors: [`cannot read ${dir}`] }
  }
  const vms = []
  const errors = []
  for (const name of listVmRecordFiles(dir)) {
    const base = name.slice(0, -5)
    try {
      const vm = JSON.parse(fs.readFileSync(path.join(dir, name), 'utf8'))
      if (vm && typeof vm === 'object') vms.push({ ...vm, id: vm.id || base })
    } catch (e) {
      errors.push(`${name}: ${e.message}`)
    }
  }
  const vmDirs = entries
    .filter((e) => e.isDirectory() && !e.name.startsWith('.') && !isReservedVmId(e.name) && e.name !== 'run')
    .map((e) => e.name)
  const chatFiles = entries
    .filter((e) => e.isFile() && e.name.endsWith('-chat.json'))
    .map((e) => e.name.slice(0, -'-chat.json'.length))
  const active = readJsonSafe(path.join(dir, 'active.json'))?.active_vm ?? null
  return { vms, vmDirs, chatFiles, active, errors }
}

const NOW_MS = '(extract(epoch FROM now()) * 1000)::bigint'
const TABLES = {
  vms: 'SELECT id, status, email FROM vms',
  vm_pools: 'SELECT id, name, enabled FROM vm_pools',
  vm_pool_members: 'SELECT pool_id, vm_id FROM vm_pool_members',
  scheduler_pools: 'SELECT id, name, enabled FROM scheduler_pools',
  scheduler_pool_members: 'SELECT pool_id, node_type, node_id FROM scheduler_pool_members',
  scheduler_node_penalties: 'SELECT node_type, node_id FROM scheduler_node_penalties',
  // Expired sticky rows only wait for their sweep (epoch ms columns).
  scheduler_sticky_bindings: `SELECT node_type, node_id FROM scheduler_sticky_bindings WHERE expires_at_ms > ${NOW_MS}`,
  sticky_sessions: `SELECT vm_id FROM sticky_sessions WHERE expires_at IS NULL OR expires_at > ${NOW_MS}`,
  accounts: 'SELECT id, vm_id, last_used_at FROM accounts',
  account_runtime: 'SELECT account_id, vm_id FROM account_runtime',
  slot_identities: 'SELECT slot_id, raw_id, provider, slot_code, active FROM slot_identities',
  api_key_pool_bindings: 'SELECT pool_id FROM api_key_pool_bindings',
  // retired_for via to_jsonb: null on a schema without the column, and no secret column is read.
  proxies:
    "SELECT id, bound_vm_id, enabled, status, owner_user_id, geo_ip, label, deleted_at, to_jsonb(p)->'retired_for' AS retired_for FROM proxies p",
}
const SETTINGS_SQL =
  "SELECT key, value FROM settings WHERE key IN ('afo_supplier_tags','gemini_slot_prefs','active_vm') OR key LIKE 'vm_test_schedule:%'"

/**
 * One READ ONLY transaction with short statement/lock timeouts. Each read runs behind
 * a savepoint: a failed table comes back `null` (listed in `errors`) and the rest go on.
 */
export async function readDb({ env = process.env, Client = pg.Client } = {}) {
  resolveDbDriver({ env }) // throws sqlite_removed, like the server
  const cfg = resolvePgConfig({ env })
  if (!cfg) return { fatal: 'no PostgreSQL connection configured' }
  const { connectionString, host, port, user, password, database, ssl, connectionTimeoutMillis } = cfg
  const client = new Client({
    ...(connectionString ? { connectionString } : { host, port, user, password, database }),
    ssl,
    connectionTimeoutMillis,
    application_name: 'vm2api-slot-inventory',
    statement_timeout: 30_000,
  })
  await client.connect()
  const out = { errors: {} }
  try {
    await client.query('BEGIN READ ONLY')
    await client.query("SET LOCAL lock_timeout = '2s'")
    const read = async (name, sql) => {
      await client.query('SAVEPOINT inv')
      try {
        const rows = (await client.query(sql)).rows
        await client.query('RELEASE SAVEPOINT inv')
        return rows
      } catch (e) {
        await client.query('ROLLBACK TO SAVEPOINT inv').catch(() => {})
        out.errors[name] = e.message
        return null
      }
    }
    for (const [name, sql] of Object.entries(TABLES)) out[name] = await read(name, sql)
    const settings = await read('settings', SETTINGS_SQL)
    out.settings = settings ? Object.fromEntries(settings.map((r) => [r.key, r.value])) : null
    return out
  } finally {
    await client.query('ROLLBACK').catch(() => {})
    await client.end().catch(() => {})
  }
}

const str = (v) => (v == null ? '' : String(v))

const parseJson = (v, fallback) => {
  if (v == null) return fallback
  if (typeof v === 'object') return v
  try {
    return JSON.parse(v)
  } catch {
    return fallback
  }
}

/** Base images new slots are built from: present on purpose with no container using them. */
export const BASE_IMAGES = [
  ...Object.values(OS_CATALOG).flatMap((o) => [o.image, o.kvm?.image]),
  // slot-desktop.mjs DESKTOP_IMAGE (not imported: it loads the slot registry and a WebSocket server)
  process.env.KIN_DESKTOP_IMAGE || `${OS_REGISTRY}/kin-desktop:debian-12`,
  process.env.KIN_KVM_STORE_BLK_IMAGE,
].filter(Boolean)

/** Container and image listings through the Docker API (GET only) on this host and each node socket. */
export async function readHosts(socketDir, { connect = localDocker } = {}) {
  const targets = [{ id: 'local', docker: connect() }]
  try {
    for (const ent of fs.readdirSync(socketDir, { withFileTypes: true })) {
      const sock = path.join(socketDir, ent.name, 'docker.sock')
      if (ent.isDirectory() && fs.existsSync(sock)) targets.push({ id: ent.name, docker: connect(sock) })
    }
  } catch {}
  const hosts = []
  for (const t of targets) {
    try {
      const ps = await dockerJson(t.docker, { path: '/containers/json?all=1', timeoutMs: 60_000 })
      const images = await dockerJson(t.docker, { path: '/images/json', timeoutMs: 60_000 })
      hosts.push({
        id: t.id,
        containers: ps.map((c) => ({
          name: str(c.Names?.[0]).replace(/^\//, ''),
          id: c.Id,
          image: c.Image,
          image_id: c.ImageID,
          state: c.State,
          status: c.Status,
          labels: c.Labels || {},
        })),
        images: images.map((i) => ({
          id: i.Id,
          tags: (i.RepoTags || []).filter((t) => t !== '<none>:<none>'),
          bytes: i.Size ?? null,
          created: i.Created ? new Date(i.Created * 1000).toISOString() : null,
        })),
      })
    } catch (e) {
      hosts.push({
        id: t.id,
        error: str(e.message || e)
          .split('\n')[0]
          .slice(0, 200),
      })
    }
  }
  return hosts
}

/** Gemini keeps deferred releases in its own file name; the Claude scope in `deleted-slots.json`. */
const DEFERRED_FILE = { claude: 'deleted-slots.json', gemini: 'deferred-releases.json' }

function readCragScope(base, scope) {
  if (!fs.existsSync(base)) return null
  const roster = readJsonSafe(path.join(base, 'private', 'roster.json'))
  const deferredRaw = readJsonSafe(path.join(base, 'private', DEFERRED_FILE[scope]))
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
      vm_id: d?.vm_id || d?.id || null,
      proven: d?.proven ?? null,
      at: d?.at || d?.deleted_at || null,
    })),
  }
}

export function readCrag(cragDataDir) {
  return {
    claude: readCragScope(path.join(cragDataDir, 'crag-subscription'), 'claude'),
    gemini: readCragScope(path.join(cragDataDir, 'crag-gemini-subscription'), 'gemini'),
  }
}

/** The host's own list: unlike GET /api/panel/gemini it never reconciles seats or recovers intents. */
async function readGemini(callHost = callGeminiHostOp) {
  const view = await callHost('list', {}, { timeoutMs: 30_000 })
  if (!Array.isArray(view?.environments)) throw new Error('gemini host list: unexpected reply')
  return view.environments
}

/** Residue of deleted proxies, judged against the proxy rows and slot records just read. */
function readEgressResidue({ root, proxies, vms }) {
  if (!proxies || !vms) return null
  const live = { proxyIds: proxies.map((p) => p.id), vmIds: vms.map((v) => v.id), complete: true }
  const scan = scanResidue({ projectRoot: root, ...maintenanceExecutors(), live })
  return { items: residueItems(scan), unavailable: scan.unavailable }
}

export async function collectSnapshot({
  root,
  dataDir = null,
  docker = true,
  gemini = true,
  env = process.env,
  callHost,
}) {
  const dirs = resolveDirs(root, { dataDir, env })
  const files = readSlotFiles(root)
  const db = await readDb({ env }).catch((e) => ({ fatal: e.message }))
  const errors = { files: files.errors }
  const snap = { vms: files.vms, vmDirs: files.vmDirs, chatFiles: files.chatFiles, errors }
  if (db && !db.fatal) {
    snap.db = db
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
  snap.crag = readCrag(dirs.crag)
  if (docker) {
    snap.hosts = await readHosts(dirs.clusterSockets)
    snap.baseImages = BASE_IMAGES
    try {
      snap.egressResidue = readEgressResidue({ root, proxies: snap.db?.proxies, vms: files.vms })
    } catch (e) {
      errors.egress_residue = e.message
    }
  }
  if (gemini) {
    try {
      snap.gemini = { ...(snap.gemini || {}), environments: await readGemini(callHost) }
    } catch (e) {
      errors.gemini = e.message
    }
  }
  return snap
}

async function main() {
  const { values } = parseArgs({
    options: {
      root: { type: 'string' },
      'data-dir': { type: 'string' },
      out: { type: 'string' },
      sample: { type: 'string' },
      json: { type: 'boolean' },
      'no-docker': { type: 'boolean' },
      'no-gemini': { type: 'boolean' },
    },
  })
  const root = path.resolve(values.root || process.env.VM2API_PROJECT_ROOT || process.cwd())
  const snap = await collectSnapshot({
    root,
    dataDir: values['data-dir'] || null,
    docker: !values['no-docker'],
    gemini: !values['no-gemini'],
  })
  const report = buildInventory(snap)
  report.root = root
  report.collect_errors = snap.errors
  if (values.out) fs.writeFileSync(values.out, JSON.stringify(report, null, 2), { mode: 0o600 })
  if (values.json) process.stdout.write(JSON.stringify(report, null, 2) + '\n')
  else process.stdout.write(renderInventoryMarkdown(report, { sample: Number(values.sample) || 5 }) + '\n')
}

if (import.meta.url === `file://${process.argv[1]}`) {
  main().catch((e) => {
    console.error(e?.stack || e)
    process.exit(1)
  })
}
