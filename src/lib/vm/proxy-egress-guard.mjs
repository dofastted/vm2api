import { execFile } from 'node:child_process'
import { mapPool } from '../core/map-pool.mjs'
import { HOLD_MAINTENANCE } from '../pool/schedule-state.mjs'
import { egressEnabled, networkName as egressNetworkName, slotNetworkForVm } from './egress.mjs'
import { isHostCodexSlot } from './runtime-kind.mjs'
import { isSharedNetwork } from './shared-egress.mjs'
import { slotHost } from './slot-host.mjs'
import { clearScheduleHold, getVm, listVms } from './vm-registry.mjs'
import { inspectContainerOutcome, containerName as slotContainerName } from './vm-runtime.mjs'

/** Maintenance tag the proxy rebind routes write while a slot's container is still on its old egress network. */
export const REBIND_EGRESS_STALE_TAG = 'proxy_rebind_egress_stale'

function dockerExecCaptureAsync(args, timeoutMs = 10_000, killSignal = 'SIGTERM') {
  return new Promise((resolve) => {
    execFile(
      args[0],
      args.slice(1),
      { encoding: 'utf8', timeout: timeoutMs, killSignal, maxBuffer: 1024 * 1024 },
      (error, stdout, stderr) => {
        if (error) {
          resolve({
            ok: false,
            stdout: '',
            stderr: String(stderr || error.message || error),
          })
          return
        }
        resolve({ ok: true, stdout: String(stdout || '') })
      },
    )
  })
}

function expectedNetwork(vm, proxyId, enabled = egressEnabled()) {
  if (!enabled || process.env.KIN_CRS_MOCK === '1') return ''
  if (vm && (vm.node_id || isHostCodexSlot(vm) || slotHost(vm).native)) return ''
  return slotNetworkForVm({
    ...(vm && typeof vm === 'object' ? vm : {}),
    proxy: { ...(vm?.proxy && typeof vm.proxy === 'object' ? vm.proxy : {}), id: proxyId },
  })
}

/**
 * Verify whether a local slot's running Docker container is attached to the expected egress network
 * for `proxyId` (supporting both `per-vm` `kin-eg-<proxyId>` and `shared` `kin-eg-shared*` modes).
 *
 * Returns:
 * - `{ ok: true, checked: false }` when egress is disabled, mocked, remote (`vm.node_id`), native, or host-Codex
 * - `{ ok: true, checked: true, running: false }` when the slot container is absent or stopped
 * - `{ ok: true, checked: true, network }` when the running container is on the expected network
 * - `{ ok: false, checked: true, network, want }` when the running container remained on an older network
 * - `{ ok: null, checked: false, error }` when Docker inspect failed
 */
export function slotEgressFollowsProxy(
  vmId,
  proxyId,
  { vm = null, inspect = inspectContainerOutcome, enabled = egressEnabled() } = {},
) {
  const want = expectedNetwork(vm, proxyId, enabled)
  if (!want) return { ok: true, checked: false }
  const outcome = inspect(slotContainerName(vmId))
  if (outcome?.status === 'missing') return { ok: true, checked: true, running: false }
  if (outcome?.status !== 'found') {
    return { ok: null, checked: false, error: outcome?.error || 'inspect_failed' }
  }
  const c = outcome.container
  if (!c?.running) return { ok: true, checked: true, running: false }
  return (c.networkMode || '') === want
    ? { ok: true, checked: true, network: want }
    : { ok: false, checked: true, network: c.networkMode || '', want }
}

async function checkReboundContainer(vmId, proxyId, { vm }) {
  const want = expectedNetwork(vm, proxyId)
  if (!want) return { ok: true, checked: false }
  const result = await dockerExecCaptureAsync(
    ['docker', 'inspect', '--format', '{{.State.Running}}|{{.HostConfig.NetworkMode}}', slotContainerName(vmId)],
    3000,
    'SIGKILL',
  )
  return { ok: result.ok && result.stdout.trim() === `true|${want}`, checked: true }
}

const activeSweeps = new Set()

/**
 * Lift `proxy_rebind_egress_stale` from slots whose container is verifiably back on the bound proxy's
 * egress network. The rebind routes write that hold when their one post-reload check fails, and nothing
 * else looks at it again: the proxy probe only interprets proxy holds, so a slot whose container and exit
 * had recovered stayed out of the pool until someone cleared it by hand.
 *
 * The hold is lifted only on evidence: the container is running on the expected network, or the check no
 * longer applies (egress disabled, remote node, native or host-Codex slot). A stranded container, a failed
 * `docker inspect`, and a stopped or missing container (nothing proves which network it restarts on) all
 * keep the hold. The lift is pinned to the hold that was inspected, so a newer rebind that rewrote the
 * hold while the check ran is left alone.
 *
 * Returns the ids of the slots whose hold was lifted.
 */
export async function reconcileRebindEgressStaleHolds(
  projectRoot,
  { check = checkReboundContainer, isActive = () => true } = {},
) {
  if (!isActive() || activeSweeps.has(projectRoot)) return []
  activeSweeps.add(projectRoot)
  try {
    const candidates = listVms(projectRoot).filter(
      ({ schedule_hold: hold, proxy }) =>
        hold?.reason === HOLD_MAINTENANCE && hold.detail?.tag === REBIND_EGRESS_STALE_TAG && hold.at && proxy?.id,
    )
    const lifted = await mapPool(candidates, 4, async ({ id, proxy, schedule_hold: hold }) => {
      if (!isActive()) return null
      try {
        const vm = getVm(projectRoot, id, { mergeRuntime: false })
        if (vm?.proxy?.id !== proxy.id) return null
        const network = expectedNetwork(vm, proxy.id)
        const verdict = await check(id, proxy.id, { vm })
        if (!isActive() || verdict?.ok !== true || verdict.running === false) return null
        let matched = false
        const after = clearScheduleHold(projectRoot, id, HOLD_MAINTENANCE, {
          tag: REBIND_EGRESS_STALE_TAG,
          at: hold.at,
          guard: (current) => {
            matched = current.proxy?.id === proxy.id && expectedNetwork(current, proxy.id) === network
            return matched
          },
        })
        return matched && after && !after.schedule_hold ? id : null
      } catch {
        console.warn(`[egress-guard] ${id} stale-egress check deferred`)
        return null
      }
    })
    return lifted.filter(Boolean)
  } finally {
    activeSweeps.delete(projectRoot)
  }
}

const EGRESS_HELPER_CONTAINER_RE = /^(?:kin-cp-egress-|kin-egress|kin-eg-|kin-proxy-|kin-.+-egress$)/

/**
 * Return local slot IDs whose container is still attached to `proxyId`'s per-proxy Docker egress
 * network (`kin-eg-<proxyId>`). Egress sidecar helpers (`kin-cp-egress-*`, `kin-egress*`, `kin-eg-*`,
 * `kin-*-egress`) and shared-mode networks (`kin-eg-shared*`) are ignored.
 *
 * A slot's container name is `containerName(vmId)`, which drops the `vm-` prefix (`vm-06` -> `kin-06`),
 * so the name alone does not give back the slot id the panel shows. Pass `vmIds` (the registry's slot
 * ids) to map each container back to its real id; a container that matches none of them is reported
 * under its name without the `kin-` prefix.
 */
export async function slotsStillOnEgress(proxyId, { run = dockerExecCaptureAsync, vmIds = [] } = {}) {
  const netName = egressNetworkName(proxyId)
  if (!netName || isSharedNetwork(netName)) return []
  const r = await run(['docker', 'network', 'inspect', '--format', '{{range .Containers}}{{.Name}} {{end}}', netName])
  if (!r?.ok) return []
  const idByContainer = new Map((Array.isArray(vmIds) ? vmIds : []).map((id) => [slotContainerName(id), String(id)]))
  return String(r.stdout || '')
    .split(/\s+/)
    .map((n) => n.trim())
    .filter((n) => n.startsWith('kin-') && !EGRESS_HELPER_CONTAINER_RE.test(n))
    .map((n) => idByContainer.get(n) ?? n.slice(4))
}
