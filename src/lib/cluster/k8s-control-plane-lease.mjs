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

export const DEFAULT_LEASE_NAME = 'vm2api-control-plane'
export const DEFAULT_LEASE_TTL_MS = 30_000
export const DEFAULT_RENEW_INTERVAL_MS = 10_000

export class ControlPlaneFencer {
  constructor({
    repo,
    holderId = `${process.env.HOSTNAME || 'vm2api'}-${crypto.randomBytes(6).toString('hex')}`,
    leaseName = DEFAULT_LEASE_NAME,
    leaseTtlMs = DEFAULT_LEASE_TTL_MS,
    renewIntervalMs = DEFAULT_RENEW_INTERVAL_MS,
    checkPreviousHolderIsolated = null,
    restorePersistentState = null,
    now = () => Date.now(),
  }) {
    this.repo = repo
    this.holderId = holderId
    this.leaseName = leaseName
    this.leaseTtlMs = leaseTtlMs
    this.renewIntervalMs = renewIntervalMs
    this.checkPreviousHolderIsolated = checkPreviousHolderIsolated
    this.restorePersistentState = restorePersistentState
    this.now = now

    this.state = 'recovering' // 'recovering' | 'active' | 'fenced_out' | 'stopped'
    this.ready = false
    this.notReadyReason = 'recovering_control_plane'
    this.fencingEpoch = 0
    this.reconciledOccupancy = new Map() // targetKey -> count of conservative unknown/reconciled occupancy
    this._timer = null
  }

  /**
   * Attempt to restore state, verify previous holder isolation, acquire the
   * monotonic fencing lease, and reconcile pre-crash in-flight turns.
   */
  async activate() {
    this.ready = false
    this.state = 'recovering'
    this.notReadyReason = 'restoring_persistent_state'

    if (typeof this.restorePersistentState === 'function') {
      await this.restorePersistentState()
    }

    const nowMs = this.now()
    const nowIso = new Date(nowMs).toISOString()
    const expiresIso = new Date(nowMs + this.leaseTtlMs).toISOString()
    const existing = this.repo.getControlPlaneLease(this.leaseName)

    if (!existing) {
      const inserted = this.repo.insertControlPlaneLease({
        lease_name: this.leaseName,
        holder_id: this.holderId,
        fencing_epoch: 1,
        acquired_at: nowIso,
        renewed_at: nowIso,
        expires_at: expiresIso,
        isolated_previous_holder: 'initial_boot',
        reconciled_at: null,
      })
      this.fencingEpoch = inserted.fencing_epoch
    } else if (existing.holder_id === this.holderId) {
      this.fencingEpoch = existing.fencing_epoch
      this.repo.renewControlPlaneLease({
        leaseName: this.leaseName,
        holderId: this.holderId,
        fencingEpoch: this.fencingEpoch,
        renewedAt: nowIso,
        expiresAt: expiresIso,
      })
    } else {
      // Another holder owns or owned the lease. Verify affirmative isolation proof!
      this.notReadyReason = 'awaiting_previous_leader_isolation'
      const proof =
        typeof this.checkPreviousHolderIsolated === 'function'
          ? await this.checkPreviousHolderIsolated({
              previousHolderId: existing.holder_id,
              previousEpoch: existing.fencing_epoch,
              expiresAt: existing.expires_at,
            })
          : { isolated: false, reason: 'previous_leader_isolation_unproven' }

      if (!proof || proof.isolated !== true || proof.proof_type === 'lease_timeout_only') {
        this.ready = false
        this.state = 'recovering'
        this.notReadyReason = proof?.reason || 'previous_leader_isolation_unproven'
        return {
          ok: false,
          ready: false,
          reason: this.notReadyReason,
          previousHolderId: existing.holder_id,
        }
      }

      const nextEpoch = Number(existing.fencing_epoch || 0) + 1
      const swapped = this.repo.compareAndSwapControlPlaneLease({
        leaseName: this.leaseName,
        expectedEpoch: existing.fencing_epoch,
        holderId: this.holderId,
        nextEpoch,
        acquiredAt: nowIso,
        renewedAt: nowIso,
        expiresAt: expiresIso,
        isolatedPreviousHolder: `${existing.holder_id}:${proof.proof_type || 'verified'}`,
        reconciledAt: null,
      })
      if (!swapped) {
        this.ready = false
        this.state = 'recovering'
        this.notReadyReason = 'lease_cas_conflict'
        return { ok: false, ready: false, reason: this.notReadyReason }
      }
      this.fencingEpoch = swapped.fencing_epoch
      this.repo.reconcileStaleInflightTurns(existing.holder_id, nowIso)
    }

    // Reconcile any unfinished turns conservatively (unknown occupancy != 0).
    this.reconciledOccupancy.clear()
    const openTurns = this.repo.listOpenInflightTurns()
    for (const turn of openTurns) {
      this.reconciledOccupancy.set(turn.target_key, (this.reconciledOccupancy.get(turn.target_key) || 0) + 1)
    }

    this.repo.markControlPlaneLeaseReconciled({
      leaseName: this.leaseName,
      holderId: this.holderId,
      fencingEpoch: this.fencingEpoch,
      reconciledAt: new Date(this.now()).toISOString(),
    })

    this.state = 'active'
    this.ready = true
    this.notReadyReason = null
    return {
      ok: true,
      ready: true,
      holderId: this.holderId,
      fencingEpoch: this.fencingEpoch,
      reconciledOpenTurns: openTurns.length,
    }
  }

  startRenewal() {
    if (this._timer) return
    this._timer = setInterval(() => {
      this.renewOnce()
    }, this.renewIntervalMs)
    this._timer.unref?.()
  }

  renewOnce() {
    if (this.state !== 'active') return false
    const nowMs = this.now()
    const ok = this.repo.renewControlPlaneLease({
      leaseName: this.leaseName,
      holderId: this.holderId,
      fencingEpoch: this.fencingEpoch,
      renewedAt: new Date(nowMs).toISOString(),
      expiresAt: new Date(nowMs + this.leaseTtlMs).toISOString(),
    })
    if (!ok) {
      this.ready = false
      this.state = 'fenced_out'
      this.notReadyReason = 'control_plane_lease_lost'
    }
    return ok
  }

  /**
   * Release the lease cleanly during graceful shutdown so the replacement Pod
   * can immediately verify clean handoff without ambiguity.
   */
  stop({ release = true } = {}) {
    if (this._timer) {
      clearInterval(this._timer)
      this._timer = null
    }
    this.ready = false
    if (release && this.fencingEpoch > 0) {
      this.repo.releaseControlPlaneLease({
        leaseName: this.leaseName,
        holderId: this.holderId,
        fencingEpoch: this.fencingEpoch,
      })
    }
    this.state = 'stopped'
    this.notReadyReason = 'shutting_down'
  }

  assertDispatchAllowed(requestId = null) {
    if (!this.ready || this.state !== 'active') {
      throw Object.assign(new Error(`control plane not ready: ${this.notReadyReason || this.state}`), {
        status: 503,
        code: 'control_plane_not_ready',
        reason: this.notReadyReason || this.state,
      })
    }
    if (requestId) {
      const prior = this.repo.getInflightTurn(requestId)
      if (prior && ['accepted', 'committed', 'reconciled', 'completed'].includes(prior.state)) {
        throw Object.assign(
          new Error(`request ${requestId} was already accepted (${prior.state}); refusing duplicate dispatch`),
          {
            status: 409,
            code: 'duplicate_accepted_turn',
            priorState: prior.state,
            metered: prior.metered,
          },
        )
      }
    }
  }

  beginTurn({ requestId, targetType, targetKey }) {
    this.assertDispatchAllowed(requestId)
    this.repo.recordInflightTurn(
      {
        requestId,
        holderId: this.holderId,
        fencingEpoch: this.fencingEpoch,
        targetType,
        targetKey,
        state: 'accepted',
        metered: false,
      },
      new Date(this.now()).toISOString(),
    )
  }

  commitTurn(requestId) {
    return this.repo.markInflightState(requestId, 'committed', {}, new Date(this.now()).toISOString())
  }

  /**
   * Complete a turn and record single-metering guarantee: returns `{ shouldMeter: true }`
   * at most once per accepted requestId across control-plane restarts.
   */
  completeTurn(requestId, { aborted = false } = {}) {
    const existing = this.repo.getInflightTurn(requestId)
    const shouldMeter = Boolean(existing && !existing.metered && !aborted)
    this.repo.markInflightState(
      requestId,
      aborted ? 'aborted' : 'completed',
      { metered: shouldMeter ? true : (existing?.metered ?? false) },
      new Date(this.now()).toISOString(),
    )
    if (existing?.target_key) {
      const prev = this.reconciledOccupancy.get(existing.target_key) || 0
      if (prev > 1) this.reconciledOccupancy.set(existing.target_key, prev - 1)
      else this.reconciledOccupancy.delete(existing.target_key)
    }
    return { shouldMeter, alreadyMetered: Boolean(existing?.metered) }
  }

  conservativeOccupancy(targetKey) {
    return this.reconciledOccupancy.get(targetKey) || 0
  }

  status() {
    return {
      ready: this.ready,
      state: this.state,
      holder_id: this.holderId,
      fencing_epoch: this.fencingEpoch,
      not_ready_reason: this.notReadyReason,
      reconciled_open_targets: Object.fromEntries(this.reconciledOccupancy.entries()),
    }
  }
}
