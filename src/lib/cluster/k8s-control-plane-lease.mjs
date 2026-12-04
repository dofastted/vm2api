/**
 * D5 Single-Active Control-Plane Fencing & In-Flight Occupancy Reconciliation.
 *
 * Invariants (PRD AC #6, Design §故障与兼容 & §部署、凭证与故障证明):
 * 1. Only one active vm2api control-plane instance may dispatch traffic.
 * 2. On Pod replacement/restart, the replacement starts NOT ready (`ready=false`,
 *    rejecting new dispatches) until:
 *    a) Persistent state is restored (DB + slot/account bindings + admin-disabled state)
 *    b) Previous control-plane holder is provably isolated (clean release OR
 *       external isolation proof; lease expiry alone is NOT isolation proof when
 *       previous holder status is unproven!)
 *    c) Monotonic fencing epoch is acquired via CAS
 *    d) Unfinished in-flight turns from the prior epoch are reconciled:
 *       unknown occupancy is preserved conservatively (never treated as 0), and
 *       already-accepted request IDs are fenced against duplicate dispatch & double metering.
 */

import crypto from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'
import { isVmRecordFile } from '../vm/vm-file.mjs'
import { InClusterK8sClient } from './k8s-client.mjs'

export const DEFAULT_LEASE_NAME = 'vm2api-control-plane'
export const DEFAULT_LEASE_TTL_MS = 30_000
export const DEFAULT_RENEW_INTERVAL_MS = 10_000

function parseHolder(holderId) {
  const [namespace, name, uid, node, nonce, extra] = holderId.split('/')
  if (!namespace || !name || !uid || !node || !nonce || extra !== undefined) return null
  return { namespace, name, uid, node }
}

export function createK8sControlPlaneFencer({ repo, projectRoot, dataDir, env = process.env, client, ...options }) {
  const holderId = [env.POD_NAMESPACE, env.POD_NAME, env.POD_UID, env.NODE_NAME, crypto.randomUUID()].join('/')
  const holder = parseHolder(holderId)
  const kube =
    holder &&
    (client ??
      new InClusterK8sClient({
        clusterId: 'control-plane',
        namespace: holder.namespace,
        apiUrl: env.VM2API_K8S_API_URL,
        saTokenPath: env.VM2API_K8S_SA_TOKEN_PATH,
      }))
  return new ControlPlaneFencer({
    ...options,
    repo,
    holderId,
    leaseName: env.VM2API_CONTROL_PLANE_LEASE_NAME || undefined,
    checkPreviousHolderIsolated({ previousHolderId }) {
      const previous = parseHolder(previousHolderId)
      return previous
        ? kube.checkControlPlaneHolderIsolation(previous, holder)
        : { isolated: false, reason: 'previous_leader_identity_unverifiable' }
    },
    restorePersistentState() {
      if (!holder)
        throw Object.assign(new Error('Kubernetes Downward API identity is incomplete'), {
          code: 'control_plane_identity_missing',
        })
      fs.closeSync(fs.openSync(dataDir, fs.constants.O_RDONLY | fs.constants.O_DIRECTORY))
      fs.accessSync(dataDir, fs.constants.R_OK | fs.constants.W_OK | fs.constants.X_OK)
      const slots = path.join(projectRoot, 'vms')
      fs.accessSync(slots, fs.constants.R_OK | fs.constants.W_OK | fs.constants.X_OK)
      for (const file of fs.readdirSync(slots)) {
        if (!isVmRecordFile(file)) continue
        if (JSON.parse(fs.readFileSync(path.join(slots, file), 'utf8'))?.id !== file.slice(0, -5)) {
          throw new Error('invalid persisted VM slot record')
        }
      }
      repo.verifyControlPlaneState()
    },
  })
}

export class ControlPlaneFencer {
  constructor({
    repo,
    holderId = crypto.randomUUID(),
    leaseName = DEFAULT_LEASE_NAME,
    leaseTtlMs = DEFAULT_LEASE_TTL_MS,
    renewIntervalMs = DEFAULT_RENEW_INTERVAL_MS,
    retryIntervalMs = 3_000,
    checkPreviousHolderIsolated = null,
    restorePersistentState = null,
    now = () => Date.now(),
    onActive = null,
    onFence = null,
    logger = console,
  }) {
    Object.assign(this, {
      repo,
      holderId,
      leaseName,
      leaseTtlMs,
      renewIntervalMs,
      retryIntervalMs,
      checkPreviousHolderIsolated,
      restorePersistentState,
      now,
      onActive,
      onFence,
      logger,
    })
    this.state = 'recovering'
    this.notReadyReason = 'recovering_control_plane'
    this.fencingEpoch = 0
    this.expiresAt = 0
    this._timer = null
    this._retry = null
  }

  get ready() {
    return this.state === 'active' && this.now() < this.expiresAt
  }

  start() {
    if (this._retry || this.state !== 'recovering') return
    const attempt = async () => {
      if (this.state !== 'recovering') return
      try {
        const result = await this.activate()
        if (result.ok && this.state === 'active') {
          this.startRenewal()
          this.onActive?.(result)
          return
        }
      } catch (err) {
        if (this.state === 'recovering') {
          this.notReadyReason =
            err?.code === 'control_plane_identity_missing'
              ? err.code
              : this.notReadyReason === 'restoring_persistent_state'
                ? 'persistent_state_unavailable'
                : 'control_plane_activation_failed'
          this.logger.warn('[k8s-fencing] activation deferred:', this.notReadyReason)
        }
      }
      if (this.state === 'recovering') this._retry = setTimeout(attempt, this.retryIntervalMs).unref()
    }
    this._retry = setTimeout(attempt, 0).unref()
  }

  async activate() {
    if (this.state !== 'recovering') return { ok: false, reason: this.state }
    this.notReadyReason = 'restoring_persistent_state'
    await this.restorePersistentState?.()
    if (this.state !== 'recovering') return { ok: false, reason: this.state }

    const { leaseName, holderId } = this
    const existing = this.repo.getControlPlaneLease(leaseName)
    let proofType = 'initial_boot'
    if (existing && existing.holder_id !== holderId) {
      this.notReadyReason = 'awaiting_previous_leader_isolation'
      if (existing.isolated_previous_holder === 'clean_release') {
        proofType = 'clean_release'
      } else {
        const proof = await this.checkPreviousHolderIsolated?.({
          previousHolderId: existing.holder_id,
          previousEpoch: existing.fencing_epoch,
          expiresAt: existing.expires_at,
        })
        if (this.state !== 'recovering') return { ok: false, reason: this.state }
        if (!proof?.isolated || !['pod_terminated_and_detached', 'node_fenced'].includes(proof.proof_type)) {
          this.notReadyReason = proof?.reason || 'previous_leader_isolation_unproven'
          return { ok: false, reason: this.notReadyReason }
        }
        proofType = proof.proof_type
      }
    }

    const nowMs = this.now()
    const now = new Date(nowMs).toISOString()
    const expiresAt = nowMs + this.leaseTtlMs
    const expires = new Date(expiresAt).toISOString()
    const epoch = Number(existing?.fencing_epoch ?? 0)
    let acquired
    if (!existing) {
      acquired = this.repo.insertControlPlaneLease({
        lease_name: leaseName,
        holder_id: holderId,
        fencing_epoch: 1,
        acquired_at: now,
        renewed_at: now,
        expires_at: expires,
        isolated_previous_holder: proofType,
      })
    } else if (existing.holder_id === holderId) {
      // Retry reconciliation after a database error interrupted activation after the CAS.
      acquired = this.repo.renewControlPlaneLease({
        leaseName,
        holderId,
        fencingEpoch: epoch,
        renewedAt: now,
        expiresAt: expires,
      })
    } else {
      acquired = this.repo.compareAndSwapControlPlaneLease({
        leaseName,
        expectedEpoch: epoch,
        holderId,
        nextEpoch: epoch + 1,
        acquiredAt: now,
        renewedAt: now,
        expiresAt: expires,
        isolatedPreviousHolder: `${existing.holder_id}:${proofType}`,
      })
    }
    if (!acquired) {
      this.notReadyReason = 'lease_cas_conflict'
      return { ok: false, reason: this.notReadyReason }
    }
    this.fencingEpoch = existing?.holder_id === holderId ? epoch : epoch + 1
    this.repo.reconcileStaleInflightTurns(holderId, now)
    if (
      !this.repo.markControlPlaneLeaseReconciled({
        leaseName,
        holderId,
        fencingEpoch: this.fencingEpoch,
        reconciledAt: now,
      })
    ) {
      this.notReadyReason = 'control_plane_lease_lost'
      return { ok: false, reason: this.notReadyReason }
    }

    this.expiresAt = expiresAt
    this.state = 'active'
    this.notReadyReason = null
    return { ok: true, ready: this.ready, holderId, fencingEpoch: this.fencingEpoch }
  }

  startRenewal() {
    if (this._timer) return
    this._timer = setInterval(() => this.renewOnce(), this.renewIntervalMs).unref()
  }

  renewOnce() {
    if (this.state !== 'active') return false
    const nowMs = this.now()
    const expiresAt = nowMs + this.leaseTtlMs
    try {
      if (
        this.ready &&
        this.repo.renewControlPlaneLease({
          leaseName: this.leaseName,
          holderId: this.holderId,
          fencingEpoch: this.fencingEpoch,
          renewedAt: new Date(nowMs).toISOString(),
          expiresAt: new Date(expiresAt).toISOString(),
        })
      ) {
        this.expiresAt = expiresAt
        return true
      }
    } catch {
      this.logger.warn('[k8s-fencing] lease renewal failed; dispatch fenced')
    }
    clearInterval(this._timer)
    this._timer = null
    this.state = 'fenced_out'
    this.notReadyReason = 'control_plane_lease_lost'
    this.onFence?.()
    return false
  }

  stop({ release = true } = {}) {
    clearTimeout(this._retry)
    clearInterval(this._timer)
    this._retry = null
    this._timer = null
    this.state = 'stopped'
    this.notReadyReason = 'shutting_down'
    if (release && this.fencingEpoch > 0) {
      return this.repo.releaseControlPlaneLease({
        leaseName: this.leaseName,
        holderId: this.holderId,
        fencingEpoch: this.fencingEpoch,
        releasedAt: new Date(this.now()).toISOString(),
      })
    }
    return false
  }

  dispatchUnavailable() {
    const reason = this.notReadyReason || 'control_plane_lease_lost'
    return Object.assign(new Error(`control plane not ready: ${reason}`), {
      status: 503,
      code: 'control_plane_not_ready',
      reason,
    })
  }

  assertDispatchAllowed(requestId = null) {
    if (!this.ready) throw this.dispatchUnavailable()
    if (requestId) {
      const prior = this.repo.getInflightTurn(requestId)
      if (prior)
        throw Object.assign(new Error(`request ${requestId} was already accepted (${prior.state})`), {
          status: 409,
          code: 'duplicate_accepted_turn',
          priorState: prior.state,
          metered: prior.metered,
        })
    }
  }

  beginTurn({ requestId, targetType, targetKey }) {
    if (!this.ready) throw this.dispatchUnavailable()
    const inserted = this.repo.recordInflightTurn(
      {
        requestId,
        targetType,
        targetKey,
        holderId: this.holderId,
        fencingEpoch: this.fencingEpoch,
        leaseName: this.leaseName,
      },
      new Date(this.now()).toISOString(),
    )
    if (!inserted) {
      this.assertDispatchAllowed(requestId)
      throw this.dispatchUnavailable()
    }
  }

  commitTurn(requestId) {
    return this.repo.commitInflightTurn(
      {
        requestId,
        leaseName: this.leaseName,
        holderId: this.holderId,
        fencingEpoch: this.fencingEpoch,
      },
      new Date(this.now()).toISOString(),
    )
  }

  completeTurn(requestId, { aborted = false, uncertain = false } = {}) {
    const settled = this.repo.settleInflightTurn(
      {
        requestId,
        aborted,
        uncertain,
        leaseName: this.leaseName,
        holderId: this.holderId,
        fencingEpoch: this.fencingEpoch,
      },
      new Date(this.now()).toISOString(),
    )
    return {
      settled,
      shouldMeter: settled && !aborted && !uncertain,
      alreadyMetered: !settled && Boolean(this.repo.getInflightTurn(requestId)?.metered),
    }
  }

  conservativeOccupancy(targetKey) {
    return this.repo.reconciledOccupancy(targetKey)
  }

  reconciledTargets() {
    return this.ready ? this.repo.reconciledTargets() : null
  }

  status() {
    return {
      ready: this.ready,
      state: this.state,
      holder_id: this.holderId,
      fencing_epoch: this.fencingEpoch,
      not_ready_reason: this.notReadyReason || (this.ready ? null : 'control_plane_lease_lost'),
      reconciled_open_targets: this.reconciledTargets() ?? {},
    }
  }
}
