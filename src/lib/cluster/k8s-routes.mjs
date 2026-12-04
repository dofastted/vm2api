/**
 * /api/panel/cluster/k8s/* — HTTP routes for Kubernetes cluster management,
 * CRAG single-slot workloads, Gemini multi-account shard StatefulSets, D4 seat
 * recovery evaluation, D5 single-active control-plane status, and D6 node
 * baseline preflight.
 *
 * Auth + ACL are enforced by the panel handler (`admin` for all mutations,
 * `super` read-only on cluster listing). No secret tokens are ever returned.
 */

import { K8sClientError } from './k8s-client.mjs'
import { ClusterError } from './ssh-link.mjs'

const PREFIX = '/api/panel/cluster/k8s'
const CLUSTER_RE = /^\/api\/panel\/cluster\/k8s\/([a-z0-9][a-z0-9-]{0,62})(\/.*)?$/
const MAX_BODY = 128 * 1024

export function createK8sClusterRoutes({ manager, fencer = null, json, readBody, ok }) {
  function fail(res, err) {
    if (err instanceof K8sClientError || err instanceof ClusterError) {
      return json(res, err.status || 500, {
        ok: false,
        error: {
          type: 'k8s_cluster',
          code: err.code || 'k8s_cluster_error',
          message: err.message || String(err),
          ...(err.seatState ? { seat_state: err.seatState } : {}),
          ...(err.seatPauseReason ? { seat_pause_reason: err.seatPauseReason } : {}),
        },
      })
    }
    const status = Number.isInteger(err?.status) && err.status >= 400 && err.status <= 599 ? err.status : 500
    const code = typeof err?.code === 'string' && err.code ? err.code : 'k8s_cluster_error'
    return json(res, status, {
      ok: false,
      error: { type: 'k8s_cluster', code, message: err?.message || String(err) },
    })
  }

  async function route(req, res, url) {
    const p = url.pathname
    const m = req.method

    if (p === PREFIX && m === 'GET') {
      return json(
        res,
        200,
        ok({
          items: manager.list(),
          control_plane: fencer ? fencer.status() : null,
        }),
      )
    }
    if (p === `${PREFIX}/control-plane` && m === 'GET') {
      return json(res, 200, ok(fencer ? fencer.status() : { state: 'unmanaged', ready: true }))
    }
    if (p === `${PREFIX}/probe` && m === 'POST') {
      const body = await readBody(req, MAX_BODY)
      return json(res, 200, ok(await manager.probe(body)))
    }
    if (p === PREFIX && m === 'POST') {
      const body = await readBody(req, MAX_BODY)
      return json(res, 201, ok(manager.add(body)))
    }

    const cm = CLUSTER_RE.exec(p)
    if (!cm) return false
    const clusterId = cm[1]
    const sub = cm[2] || ''

    if (sub === '' && m === 'GET') return json(res, 200, ok(manager.get(clusterId)))
    if (sub === '' && m === 'PATCH') {
      const body = await readBody(req, MAX_BODY)
      return json(res, 200, ok(manager.update(clusterId, body)))
    }
    if (sub === '' && m === 'DELETE') {
      const deleted = manager.removeCluster(clusterId)
      if (!deleted) throw new K8sClientError(404, 'k8s_cluster_not_found', `K8S cluster '${clusterId}' not found`)
      return json(res, 200, ok({ id: clusterId }))
    }
    if (sub === '/health' && m === 'POST') {
      return json(res, 200, ok(await manager.checkHealth(clusterId)))
    }
    if (sub === '/preflight' && m === 'POST') {
      return json(res, 200, ok(await manager.preflight(clusterId)))
    }
    if (sub === '/drain' && m === 'POST') {
      return json(res, 200, ok(await manager.drainCluster(clusterId)))
    }
    if (sub === '/revoke' && m === 'POST') {
      return json(res, 200, ok(await manager.revokeCluster(clusterId)))
    }

    // CRAG single-slot workloads
    const cragMatch = /^\/crag-slots\/([a-z0-9][a-z0-9-]{0,62})(?:\/(reconcile|recovery|drain))?$/.exec(sub)
    if (cragMatch) {
      const slotId = cragMatch[1]
      const action = cragMatch[2] || ''
      if (action === 'reconcile' && m === 'POST') {
        const body = await readBody(req, MAX_BODY)
        return json(res, 200, ok(await manager.reconcileCragSlot(clusterId, slotId, body)))
      }
      if (action === 'recovery' && m === 'POST') {
        const body = await readBody(req, MAX_BODY)
        return json(res, 200, ok(await manager.evaluateCragSlotRecovery(clusterId, slotId, body)))
      }
      if (action === 'drain' && m === 'POST') {
        return json(res, 200, ok(await manager.drainCragSlot(clusterId, slotId)))
      }
      if (!action && m === 'DELETE') {
        return json(res, 200, ok(await manager.removeCragSlot(clusterId, slotId)))
      }
    }

    // Gemini multi-account shard workloads & per-account bindings
    const gemShardMatch = /^\/gemini-shards\/([a-z0-9][a-z0-9-]{0,62})(?:\/(reconcile|recovery|drain|accounts))?$/.exec(
      sub,
    )
    if (gemShardMatch) {
      const shardId = gemShardMatch[1]
      const action = gemShardMatch[2] || ''
      if (action === 'reconcile' && m === 'POST') {
        const body = await readBody(req, MAX_BODY)
        return json(res, 200, ok(await manager.reconcileGeminiShard(clusterId, shardId, body)))
      }
      if (action === 'recovery' && m === 'POST') {
        const body = await readBody(req, MAX_BODY)
        return json(res, 200, ok(await manager.evaluateGeminiShardRecovery(clusterId, shardId, body)))
      }
      if (action === 'drain' && m === 'POST') {
        return json(res, 200, ok(await manager.drainGeminiShard(clusterId, shardId)))
      }
      if (action === 'accounts' && m === 'POST') {
        const body = await readBody(req, MAX_BODY)
        return json(res, 201, ok(manager.upsertGeminiAccount(clusterId, shardId, body)))
      }
      if (action === 'accounts' && m === 'GET') {
        return json(res, 200, ok({ items: manager.listGeminiAccounts({ clusterId, shardId }) }))
      }
      if (!action && m === 'DELETE') {
        return json(res, 200, ok(await manager.removeGeminiShard(clusterId, shardId)))
      }
    }

    const gemAcctMatch = /^\/gemini-shards\/([a-z0-9][a-z0-9-]{0,62})\/accounts\/([^/]+)$/.exec(sub)
    if (gemAcctMatch) {
      const shardId = gemAcctMatch[1]
      let accountId
      try {
        accountId = decodeURIComponent(gemAcctMatch[2])
      } catch {
        throw new K8sClientError(400, 'invalid_account_id', 'invalid account_id encoding')
      }
      const targetKey = `k8s:${clusterId}:gemini:${shardId}:${accountId}`
      if (m === 'PATCH') {
        const body = await readBody(req, MAX_BODY)
        if (typeof body.enabled === 'boolean') {
          return json(res, 200, ok(manager.setGeminiAccountEnabled(targetKey, body.enabled)))
        }
        return json(res, 200, ok(manager.upsertGeminiAccount(clusterId, shardId, { ...body, account_id: accountId })))
      }
      if (m === 'DELETE') {
        const deleted = manager.removeGeminiAccount(targetKey)
        if (!deleted) {
          throw new K8sClientError(404, 'k8s_gemini_account_not_found', `account '${targetKey}' not found`)
        }
        return json(res, 200, ok({ id: targetKey, deleted: true }))
      }
    }

    return false
  }

  async function handle(req, res, url) {
    if (url.pathname !== PREFIX && !url.pathname.startsWith(`${PREFIX}/`)) return false
    if (!manager) {
      return json(res, 503, {
        ok: false,
        error: { type: 'k8s_cluster', code: 'k8s_unavailable', message: 'Kubernetes cluster manager is not enabled' },
      })
    }
    try {
      const handled = await route(req, res, url)
      if (handled === false) {
        return json(res, 404, { ok: false, error: { type: 'k8s_cluster', code: 'not_found', message: 'not found' } })
      }
      return true
    } catch (err) {
      return fail(res, err)
    }
  }

  return { handle }
}
