#!/usr/bin/env node
/**
 * Unified VM maintenance CLI.
 *
 * Usage:
 *   node scripts/vm-maintain.mjs [root] [--dry-run | --apply] [options]
 *
 * Inspects live VMs across DB/vms/*.json, Docker/KVM runtime, host
 * slot-state.ext4/disk.qcow2 sizes, and guest `df` occupancy; batch-migrates
 * legacy config/logical/circuit drift; and performs safe rolling offline disk
 * expansion before ENOSPC / continuation_storage_error occurs.
 */
import fs from 'node:fs'
import http from 'node:http'
import path from 'node:path'
import { pathToFileURL } from 'node:url'
import { readRoutingConfigFile } from '../node/src/lib/core/config.mjs'
import { closeDatabaseAsync, openDatabaseAsync } from '../node/src/lib/db/database.mjs'
import { unitCircuit } from '../node/src/lib/pool/unit-circuit.mjs'
import { isValidVmId } from '../node/src/lib/vm/vm-file.mjs'
import {
  DEFAULT_DISK_WARN_PCT,
  MAINTAIN_COMPONENTS,
  formatMaintainTable,
  maintainFleet,
  normalizeMaintainComponents,
} from '../node/src/lib/vm/vm-maintain.mjs'

const VALUE_FLAGS = new Set(['root', 'ids', 'components', 'concurrency', 'disk-warn-pct', 'crag-tag'])
const BOOL_FLAGS = new Set([
  'dry-run',
  'apply',
  'json',
  'recreate-outdated',
  'pull-crag',
  'no-resize',
  'strict',
  'offline',
  'help',
])

export function maintainUsage() {
  return `Usage: node scripts/vm-maintain.mjs [root] [options]

Modes:
  --dry-run             Preview inspection & remediation plan without mutating (default)
  --apply               Execute config/DB sync, logical fixes, circuit resets, disk resize, and reconcile

Options:
  --root=PATH           Project root (default: positional [root], KIN_PROJECT_ROOT, or /opt/vm2api)
  --ids=vm-01,vm-02     Comma-separated VM IDs to target
  --components=LIST     Subset of: ${MAINTAIN_COMPONENTS.join(',')}
  --concurrency=N       Rolling concurrency 1..8 (default: 2)
  --disk-warn-pct=N     Guest disk usage threshold % (default: ${DEFAULT_DISK_WARN_PCT}, range 50..99)
  --no-resize           Skip offline slot-state.ext4 / disk.qcow2 expansion under --apply
  --recreate-outdated   Allow recreating containers with outdated images or env drift
  --pull-crag           Pull CRAG release package before CRAG reconcile
  --crag-tag=TAG        Pin target CRAG release or payload tag
  --strict              Under --dry-run, exit 2 if any drift or warning is detected
  --offline             Skip live control-plane HTTP API calls
  --json                Output pure JSON report to stdout
  -h, --help            Show this help

Exit codes:
  0  Success (applied cleanly, or dry-run completed without --strict drift)
  1  One or more maintenance checks or remediations failed
  2  --strict detected pending drift or warnings in --dry-run
  64 Invalid CLI flags or arguments`
}

export function parseMaintainArgs(argv = [], env = process.env) {
  const positionals = []
  const opts = {
    dryRunExplicit: false,
    apply: false,
    json: false,
    recreateOutdated: false,
    pullCrag: false,
    noResize: false,
    strict: false,
    offline: false,
    help: false,
    root: '',
    ids: null,
    components: undefined,
    concurrency: 2,
    diskWarnPct: DEFAULT_DISK_WARN_PCT,
    cragTag: '',
  }

  for (const arg of argv) {
    if (arg === '-h' || arg === '--help') {
      opts.help = true
      continue
    }
    if (!arg.startsWith('--')) {
      if (arg.startsWith('-')) return { ok: false, error: `Unknown option: ${arg}` }
      positionals.push(arg)
      continue
    }
    const eq = arg.indexOf('=')
    if (eq > 0) {
      const key = arg.slice(2, eq)
      const val = arg.slice(eq + 1)
      if (!VALUE_FLAGS.has(key)) return { ok: false, error: `Unknown option: --${key}` }
      if (key === 'root') opts.root = val
      else if (key === 'ids') {
        const list = val
          .split(',')
          .map((s) => s.trim())
          .filter(Boolean)
        if (!list.length || list.some((id) => !isValidVmId(id))) {
          return { ok: false, error: '--ids must be a non-empty list of valid VM IDs' }
        }
        opts.ids = list
      } else if (key === 'components') {
        const list = val
          .split(',')
          .map((s) => s.trim())
          .filter(Boolean)
        const normalized = normalizeMaintainComponents(list)
        if (!normalized) {
          return { ok: false, error: `--components must be a subset of: ${MAINTAIN_COMPONENTS.join(',')}` }
        }
        opts.components = normalized
      } else if (key === 'concurrency') {
        const n = Number(val)
        if (!Number.isInteger(n) || n < 1 || n > 8) {
          return { ok: false, error: '--concurrency must be an integer from 1 to 8' }
        }
        opts.concurrency = n
      } else if (key === 'disk-warn-pct') {
        const n = Number(val)
        if (!Number.isFinite(n) || n < 50 || n > 99) {
          return { ok: false, error: '--disk-warn-pct must be between 50 and 99' }
        }
        opts.diskWarnPct = n
      } else if (key === 'crag-tag') {
        opts.cragTag = val.trim()
      }
      continue
    }

    const key = arg.slice(2)
    if (!BOOL_FLAGS.has(key)) {
      if (VALUE_FLAGS.has(key)) return { ok: false, error: `Option --${key} requires a value (--${key}=...)` }
      return { ok: false, error: `Unknown option: --${key}` }
    }
    if (key === 'dry-run') opts.dryRunExplicit = true
    else if (key === 'apply') opts.apply = true
    else if (key === 'json') opts.json = true
    else if (key === 'recreate-outdated') opts.recreateOutdated = true
    else if (key === 'pull-crag') opts.pullCrag = true
    else if (key === 'no-resize') opts.noResize = true
    else if (key === 'strict') opts.strict = true
    else if (key === 'offline') opts.offline = true
  }

  if (opts.dryRunExplicit && opts.apply) {
    return { ok: false, error: 'Cannot specify both --dry-run and --apply' }
  }
  if (positionals.length > 1) {
    return { ok: false, error: `Unexpected positional arguments: ${positionals.slice(1).join(' ')}` }
  }
  const projectRoot = String(opts.root || positionals[0] || env.KIN_PROJECT_ROOT || '/opt/vm2api').replace(/\/+$/, '')
  return {
    ok: true,
    options: {
      ...opts,
      dryRun: !opts.apply,
      projectRoot: projectRoot || '/opt/vm2api',
    },
  }
}

function loadEnvDefaults(projectRoot) {
  const envPath = path.join(projectRoot, '.env')
  const parsed = {}
  try {
    const text = fs.readFileSync(envPath, 'utf8')
    for (const rawLine of text.split(/\r?\n/)) {
      const line = rawLine.trim()
      if (!line || line.startsWith('#')) continue
      const eq = line.indexOf('=')
      if (eq <= 0) continue
      const key = line.slice(0, eq).trim()
      const val = line
        .slice(eq + 1)
        .replace(/^['"]|['"]$/g, '')
        .trim()
      parsed[key] = val
      if (!process.env[key]) process.env[key] = val
    }
  } catch {}
  return parsed
}

function callApi(base, key, method, pathname, body, timeoutMs = 30_000) {
  return new Promise((resolve, reject) => {
    const payload = body === undefined ? null : JSON.stringify(body)
    const headers = { Authorization: `Bearer ${key}` }
    if (payload !== null) headers['content-type'] = 'application/json'
    const req = http.request(new URL(pathname, base), { method, headers }, (res) => {
      let text = ''
      res.setEncoding('utf8')
      res.on('data', (chunk) => (text += chunk))
      res.on('end', () => {
        clearTimeout(timer)
        let json = null
        try {
          json = JSON.parse(text)
        } catch {}
        resolve({ status: res.statusCode, json })
      })
      res.on('error', reject)
    })
    const timer = setTimeout(() => req.destroy(new Error(`${pathname}: timed out`)), timeoutMs)
    req.on('error', (error) => {
      clearTimeout(timer)
      reject(error)
    })
    req.end(payload)
  })
}

async function detectLiveControlPlane(projectRoot, envMap) {
  const port = String(process.env.PORT || envMap.PORT || '8787')
  const base = String(process.env.KIN_AUTO_SYNC_BASE || `http://127.0.0.1:${port}`).replace(/\/+$/, '')
  const key = String(
    process.env.VM2API_API_KEY || process.env.KIN_API_KEY || envMap.VM2API_API_KEY || envMap.KIN_API_KEY || '',
  ).trim()
  if (!key) return null
  try {
    const res = await fetch(`${base}/health`, { signal: AbortSignal.timeout(2_000) })
    if (!res.ok) return null
    return { base, key }
  } catch {
    return null
  }
}

function shouldOpenDatabase(projectRoot, envMap = {}) {
  const pick = (key) => String(process.env[key] || envMap[key] || '').trim()
  const driver = pick('VM2API_DB_DRIVER').toLowerCase()
  if (driver === 'postgres') return true
  if (
    pick('DATABASE_URL') ||
    pick('VM2API_DATABASE_URL') ||
    pick('DATABASE_HOST') ||
    pick('VM2API_PG_HOST') ||
    pick('PGHOST')
  ) {
    return true
  }
  return (
    fs.existsSync(path.join(projectRoot, 'data', 'kin.db')) ||
    fs.existsSync(path.join(projectRoot, '.local', 'arm64', 'data', 'kin.db'))
  )
}

export async function runVmMaintainCli(argv = process.argv.slice(2), deps = {}) {
  const parsed = parseMaintainArgs(argv, deps.env || process.env)
  if (!parsed.ok) {
    console.error(`[vm-maintain] ${parsed.error}`)
    console.error(maintainUsage())
    return 64
  }
  const opts = parsed.options
  if (opts.help) {
    console.log(maintainUsage())
    return 0
  }

  const envMap = loadEnvDefaults(opts.projectRoot)
  let routing = {}
  try {
    routing = readRoutingConfigFile(opts.projectRoot) || {}
  } catch {}

  let dbOpened = false
  if (deps.openDb !== false && shouldOpenDatabase(opts.projectRoot, envMap)) {
    try {
      const composeFile = String(process.env.COMPOSE_FILE || envMap.COMPOSE_FILE || '')
      const dataDir = composeFile.includes('docker-compose.arm64.yml')
        ? path.join(opts.projectRoot, '.local', 'arm64', 'data')
        : path.join(opts.projectRoot, 'data')
      await openDatabaseAsync({ dataDir, enableAggregator: false })
      dbOpened = true
    } catch (err) {
      console.warn(`[vm-maintain] database open skipped: ${err?.message || err}`)
    }
  }

  const liveServer = opts.offline || deps.offline ? null : await detectLiveControlPlane(opts.projectRoot, envMap)
  const ops = { ...(deps.ops || {}) }
  if (liveServer && !ops.reconcileFleet) {
    ops.reconcileFleet = async (_root, recOpts) => {
      const res = await callApi(
        liveServer.base,
        liveServer.key,
        'POST',
        '/api/panel/fleet/reconcile',
        {
          dry_run: recOpts.dryRun === true,
          components: recOpts.components,
          ids: recOpts.ids ?? null,
          crag_tag: recOpts.cragTag || '',
          pull_crag: recOpts.pullCrag === true,
          recreate_outdated_images: recOpts.recreateOutdatedImages === true,
          concurrency: recOpts.concurrency,
        },
        30 * 60_000,
      )
      if (res.json?.data) return res.json.data
      return {
        ok: false,
        code: res.json?.error?.code || 'fleet_reconcile_api_failed',
        error: res.json?.error?.message || `HTTP ${res.status}`,
        summary: { failed: 1 },
        items: [],
      }
    }
  }
  if (liveServer && !ops.resetCircuitApi) {
    ops.resetCircuitApi = async (vmId) => {
      await callApi(
        liveServer.base,
        liveServer.key,
        'POST',
        `/api/panel/vms/${encodeURIComponent(vmId)}/circuit/reset`,
        {},
        10_000,
      ).catch(() => {})
    }
  }

  let report
  try {
    report = await maintainFleet(opts.projectRoot, {
      dryRun: opts.dryRun,
      ids: opts.ids,
      components: opts.components,
      concurrency: opts.concurrency,
      diskWarnPct: opts.diskWarnPct,
      noResize: opts.noResize,
      recreateOutdated: opts.recreateOutdated,
      pullCrag: opts.pullCrag,
      cragTag: opts.cragTag,
      routing,
      unitCircuit: dbOpened ? unitCircuit : null,
      ops,
    })
  } finally {
    if (dbOpened) {
      await closeDatabaseAsync().catch(() => {})
    }
  }

  if (opts.json) {
    console.log(JSON.stringify(report, null, 2))
  } else if (!report.ok && !report.summary) {
    console.error(`[vm-maintain] ${report.code || 'error'}: ${report.error || 'maintenance failed'}`)
  } else {
    console.log(formatMaintainTable(report))
  }

  if (String(report.code || '').startsWith('maintain_invalid_')) return 64
  if (!report.ok || Number(report.summary?.failed || 0) > 0) return 1
  if (opts.dryRun && opts.strict && (report.summary?.drift_found > 0 || report.summary?.warned > 0)) return 2
  return 0
}

const isEntrypoint =
  process.argv[1] &&
  (import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href ||
    process.argv[1].endsWith(`${path.sep}vm-maintain.mjs`) ||
    process.argv[1].endsWith('/vm-maintain.mjs'))

if (isEntrypoint) {
  const code = await runVmMaintainCli(process.argv.slice(2))
  process.exit(code)
}
