#!/usr/bin/env node
/**
 * Post-upgrade slot refresh, run inside the control-plane container. The work
 * goes through the running server: only that process holds the cluster SSH
 * links, so a standalone runFleetUpdate fails every node slot with
 * cluster_unavailable.
 *
 *   1. wait until every node that hosts a slot has a ready link
 *   2. wrap-cli sync: local slots take the new kernel / cli-node files, node
 *      slots move onto a content-hashed image with the same payload
 *   3. telemetry: publish the saved VM-native policy and await its acknowledgment
 */
import fs from 'node:fs/promises'
import http from 'node:http'
import { setTimeout as delay } from 'node:timers/promises'

const rawArgs = process.argv.slice(2)
if (rawArgs.includes('--maintain')) {
  const { runVmMaintainCli } = await import('./vm-maintain.mjs')
  const code = await runVmMaintainCli(rawArgs.filter((arg) => arg !== '--maintain'))
  process.exit(code)
}
const flags = rawArgs.filter((arg) => arg.startsWith('--'))
const positionals = rawArgs.filter((arg) => !arg.startsWith('--'))
const flagValue = (name) => {
  const prefix = `--${name}=`
  const hit = flags.find((flag) => flag.startsWith(prefix))
  return hit ? hit.slice(prefix.length) : ''
}
const hasFlag = (name) => flags.includes(`--${name}`)

const root = String(positionals[0] || process.env.KIN_PROJECT_ROOT || '/opt/vm2api').replace(/\/+$/, '')
const concurrency = Number(flagValue('concurrency') || positionals[1] || 4)
const reconcileMode = hasFlag('reconcile')
const reconcileDryRun = hasFlag('dry-run')
const reconcilePullCrag = hasFlag('pull-crag')
const reconcileRecreateOutdated = hasFlag('recreate-outdated')
const reconcileCragTag = flagValue('crag-tag')
const reconcileComponentsRaw = flagValue('components')
const reconcileComponents = reconcileComponentsRaw
  ? reconcileComponentsRaw
      .split(',')
      .map((s) => s.trim())
      .filter(Boolean)
  : undefined
const port = String(process.env.PORT || '8787')
const base = String(process.env.KIN_AUTO_SYNC_BASE || `http://127.0.0.1:${port}`).replace(/\/+$/, '')
const envKey = String(process.env.VM2API_API_KEY || process.env.KIN_API_KEY || '').trim()
const linkWaitMs = Number(process.env.KIN_FLEET_LINK_WAIT_MS || 120_000)
const readyWaitMs = Number(process.env.KIN_FLEET_READY_WAIT_MS || 120_000)
const pollMs = Number(process.env.KIN_FLEET_POLL_MS || 2_000)
// Node image builds stream the payload over SSH; fetch would give up after undici's 300 s header timeout.
const SYNC_TIMEOUT_MS = 30 * 60_000

async function apiKey() {
  if (envKey) return envKey
  try {
    const text = await fs.readFile(`${root}/.env`, 'utf8')
    const line = text.split(/\r?\n/).find((entry) => /^(?:VM2API_API_KEY|KIN_API_KEY)=/.test(entry))
    return line
      ? line
          .slice(line.indexOf('=') + 1)
          .replace(/^['"]|['"]$/g, '')
          .trim()
      : ''
  } catch {
    return ''
  }
}

function call(key, method, pathname, body, timeoutMs) {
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

async function healthReady() {
  try {
    const response = await fetch(`${base}/health`, { signal: AbortSignal.timeout(2_000) })
    return response.ok
  } catch {
    return false
  }
}

/** Panel data from a JSON response; a body without data is the request's own failure. */
function dataOf(pathname, response) {
  const data = response.json?.data
  if (data && typeof data === 'object') return data
  throw new Error(`${pathname}: ${response.json?.error?.message || `HTTP ${response.status}`}`)
}

/**
 * `/health` is the gateway's own liveness answer: with `KIN_CONTROL_PLANE=node` the panel
 * routes go to a hosted Node child that may still be binding its port, and the gateway
 * answers 502 `node_control_plane_unreachable` (503 while it starts or switches). Those
 * mean "not ready yet"; any other answer is the request's own result.
 */
function controlPlaneStarting(response) {
  if (response.status === 503) return true
  return response.status === 502 && response.json?.error?.code === 'node_control_plane_unreachable'
}

/** First panel read, retried while the control plane behind the gateway comes up (#4513). */
async function readPanelWhenReady(key, pathname) {
  const deadline = Date.now() + readyWaitMs
  for (;;) {
    let reason
    try {
      const response = await call(key, 'GET', pathname, undefined, 15_000)
      if (!controlPlaneStarting(response)) return response
      reason = response.json?.error?.code || `HTTP ${response.status}`
    } catch (error) {
      reason = error?.message || String(error)
    }
    if (Date.now() >= deadline) {
      throw new Error(`${pathname}: control plane not ready after ${readyWaitMs} ms (${reason})`)
    }
    await delay(pollMs)
  }
}

async function slotNodeIds(key) {
  const data = dataOf('/api/panel/vms', await readPanelWhenReady(key, '/api/panel/vms'))
  const vms = Array.isArray(data) ? data : data.items
  if (!Array.isArray(vms)) throw new Error('/api/panel/vms: invalid slot list')
  return [...new Set(vms.map((vm) => vm.node_id).filter(Boolean))]
}

/** Not-ready node ids once the wait ends. The server reconnects them on its own after boot. */
async function waitNodeLinks(key, nodeIds) {
  const deadline = Date.now() + linkWaitMs
  let pending = nodeIds
  for (;;) {
    try {
      const data = dataOf(
        '/api/panel/cluster/nodes',
        await call(key, 'GET', '/api/panel/cluster/nodes', undefined, 15_000),
      )
      const ready = new Set((data.items || []).filter((node) => node.link?.state === 'ready').map((node) => node.id))
      pending = nodeIds.filter((id) => !ready.has(id))
    } catch (error) {
      console.warn(`[fleet-services] node link check failed: ${error?.message || error}`)
    }
    if (!pending.length || Date.now() >= deadline) return pending
    await delay(pollMs)
  }
}

function summarizeKernelSync(report) {
  return {
    ok: report.ok === true,
    total: report.total || 0,
    ok_count: report.ok_count || 0,
    failed_count: report.failed_count || 0,
    changed_count: report.changed_count || 0,
    items: (report.items || []).map((item) => ({
      id: item.id,
      node_id: item.node_id || null,
      ok: item.ok === true,
      kernel_changed: item.kernel_changed === true,
      ...(item.ok ? {} : { code: item.code || null, error: item.error || null }),
    })),
  }
}

for (let attempt = 0; attempt < 90; attempt += 1) {
  if (await healthReady()) break
  await delay(pollMs)
}

const key = await apiKey()
if (!key) {
  console.error('[fleet-services] API key is unavailable; slot refresh skipped')
  process.exit(1)
}

try {
  const nodeIds = await slotNodeIds(key)
  if (nodeIds.length && !(reconcileMode && reconcileDryRun)) {
    const offline = await waitNodeLinks(key, nodeIds)
    // Slots on these nodes fail below with node_not_ready; the rest still update.
    if (offline.length) console.warn(`[fleet-services] node link not ready: ${offline.join(', ')}`)
  }
  if (reconcileMode) {
    const payload = {
      dry_run: reconcileDryRun,
      pull_crag: reconcilePullCrag,
      recreate_outdated_images: reconcileRecreateOutdated,
      concurrency,
      ...(reconcileCragTag ? { crag_tag: reconcileCragTag } : {}),
      ...(reconcileComponents ? { components: reconcileComponents } : {}),
    }
    const report = dataOf(
      '/api/panel/fleet/reconcile',
      await call(key, 'POST', '/api/panel/fleet/reconcile', payload, SYNC_TIMEOUT_MS),
    )
    console.log(JSON.stringify(report))
    const deferred = (report.items || []).filter((item) => item.deferred)
    if (deferred.length) {
      console.warn(
        `[fleet-services] deferred recreate (pass --recreate-outdated to confirm): ${deferred.map((item) => item.id).join(', ')}`,
      )
    }
    if (!report.ok || Number(report.summary?.failed || 0) > 0) process.exit(1)
    process.exit(0)
  }
  const kernels = summarizeKernelSync(
    dataOf(
      '/api/panel/wrap-cli/sync',
      await call(key, 'POST', '/api/panel/wrap-cli/sync', { restart: true }, SYNC_TIMEOUT_MS),
    ),
  )
  const report = dataOf(
    '/api/panel/vms/fleet-update',
    await call(key, 'POST', '/api/panel/vms/fleet-update', { action: 'telemetry', concurrency }, SYNC_TIMEOUT_MS),
  )
  console.log(JSON.stringify({ ...report, kernel_sync: kernels }))
  if (report.skipped_count) {
    for (const item of report.items || []) {
      if (!item.skipped) continue
      const container = item.telemetry?.container || item.id
      console.warn(`[fleet-services] skipped ${item.id}: container unavailable (${container})`)
    }
  }
  const unsupported = (report.items || []).filter((item) => !item.ok && item.code === 'telemetry_unsupported')
  if (unsupported.length) {
    console.warn(`[fleet-services] telemetry unsupported skipped: ${unsupported.map((item) => item.id).join(', ')}`)
  }
  // Telemetry policy confirmation is a post-upgrade nicety, not the upgrade itself:
  // a CRAG that refuses or never acknowledges the launch policy (e.g. field-shape
  // mismatch in `expected only a boolean enabled field`) leaves the slot runnable.
  // Downgrade those confirmation-shaped codes to a warning so an already-verified
  // image upgrade is not reported as failed (#4404). Slot-level breakage
  // (`telemetry_sync_failed`, `invalid_vm`, node errors, ...) still fails the run.
  const TELEMETRY_CONFIRMATION_CODES = new Set([
    'telemetry_observation_unavailable',
    'crag_telemetry_apply_unavailable',
    'telemetry_preset_publish_failed',
    'telemetry_publish_failed',
    'telemetry_publication_superseded',
    'telemetry_config_failed',
    'telemetry_not_ready',
    'telemetry_audit_unavailable',
    'telemetry_update_failed',
  ])
  const unconfirmed = (report.items || []).filter(
    (item) => !item.ok && TELEMETRY_CONFIRMATION_CODES.has(item.code),
  )
  if (unconfirmed.length) {
    console.warn(
      `[fleet-services] telemetry policy not confirmed on ${unconfirmed.map((item) => item.id).join(', ')}; inspect the per-slot report and re-run the panel telemetry sync`,
    )
  }
  const realFailures = (report.items || []).filter(
    (item) => !item.ok && item.code !== 'telemetry_unsupported' && !TELEMETRY_CONFIRMATION_CODES.has(item.code),
  )
  if (!kernels.ok || realFailures.length > 0) process.exit(1)
} catch (error) {
  console.error(`[fleet-services] ${error?.message || error}`)
  process.exit(1)
}
