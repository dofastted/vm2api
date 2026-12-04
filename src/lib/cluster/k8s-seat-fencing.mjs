/**
 * D4 (same-cluster node-change seat recovery) and D6 (dedicated worker node
 * security baseline admission) pure policy evaluators.
 *
 * Invariants:
 * - D4: A seat (CRAG slot or Gemini account) recovers automatically on a new
 *   Pod ONLY when BOTH (1) original license & device binding remain valid AND
 *   (2) the previous instance is provably isolated and cannot continue serving.
 *   Node heartbeat timeout, Pod name reuse, or new volume mount alone are
 *   EXPLICITLY rejected as isolation proof. Manual admin disable is never
 *   cleared by automatic recovery.
 * - D6: Inference containers never run privileged. Nodes lacking verified
 *   sandbox or account-level egress isolation keep workloads unschedulable with
 *   an operator-visible reason; policy is never relaxed and egress never falls
 *   back to direct.
 */

export const REQUIRED_NODE_BASELINE_LABELS = Object.freeze({
  'vm2api.org/crag-sandbox-verified': 'true',
  'vm2api.org/egress-isolated': 'true',
})

const VALID_ISOLATION_PROOF_TYPES = new Set(['pod_terminated_and_detached', 'node_fenced', 'graceful_drain_confirmed'])

const NON_PROOF_TYPES = new Set([
  'node_heartbeat_timeout_not_isolation_proof',
  'heartbeat_timeout',
  'pod_name_reused',
  'pod_record_absent_unproven',
  'volume_mounted',
  'old_pod_still_running',
  'unproven',
])
/**
 * Evaluate whether a CRAG slot or Gemini account may automatically resume
 * serving on `candidatePodUid`.
 */
export function evaluateSeatRecovery({
  existingPodUid = null,
  candidatePodUid = null,
  isolationProof = null,
  licenseValid = false,
  deviceBindingValid = true,
  manualPaused = false,
  enabled = true,
} = {}) {
  if (manualPaused || enabled === false) {
    return {
      allowDispatch: false,
      seatState: 'manual_paused',
      reason: 'admin_disabled',
      activePodUid: existingPodUid || null,
    }
  }

  if (!candidatePodUid) {
    return {
      allowDispatch: false,
      seatState: 'recovery_paused',
      reason: 'candidate_pod_missing',
      activePodUid: existingPodUid || null,
    }
  }

  if (!licenseValid) {
    return {
      allowDispatch: false,
      seatState: 'recovery_paused',
      reason: 'license_invalid',
      activePodUid: existingPodUid || null,
    }
  }

  if (!deviceBindingValid) {
    return {
      allowDispatch: false,
      seatState: 'recovery_paused',
      reason: 'device_binding_invalid',
      activePodUid: existingPodUid || null,
    }
  }

  // First activation or unchanged live Pod UID: seat already belongs to this instance.
  if (!existingPodUid || existingPodUid === candidatePodUid) {
    return {
      allowDispatch: true,
      seatState: 'active',
      reason: null,
      activePodUid: candidatePodUid,
    }
  }

  // Node/Pod change: require affirmative isolation proof of previous instance.
  const proofType = String(isolationProof?.proof_type || isolationProof?.proofType || 'unproven')
  const isolated =
    isolationProof?.isolated === true && VALID_ISOLATION_PROOF_TYPES.has(proofType) && !NON_PROOF_TYPES.has(proofType)

  if (!isolated) {
    const reason =
      proofType === 'node_heartbeat_timeout_not_isolation_proof' || proofType === 'heartbeat_timeout'
        ? 'node_heartbeat_timeout_not_isolation_proof'
        : proofType === 'old_pod_still_running'
          ? 'old_instance_still_running'
          : proofType === 'pod_record_absent_unproven'
            ? 'pod_record_absent_unproven'
            : proofType === 'pod_name_reused'
              ? 'pod_name_reused'
              : 'old_instance_isolation_unproven'
    return {
      allowDispatch: false,
      seatState: 'recovery_paused',
      reason,
      activePodUid: existingPodUid,
    }
  }

  return {
    allowDispatch: true,
    seatState: 'active',
    reason: null,
    activePodUid: candidatePodUid,
  }
}

/**
 * Evaluate D6 dedicated worker node baseline readiness.
 * Never elevates container privilege or falls back to direct egress.
 */
export function evaluateNodeBaseline({
  nodes = [],
  requiredLabels = REQUIRED_NODE_BASELINE_LABELS,
  workloadKind = 'crag_slot',
} = {}) {
  const reqEntries = Object.entries(requiredLabels || REQUIRED_NODE_BASELINE_LABELS)
  const verifiedNodes = []
  const rejectedNodes = []

  for (const node of Array.isArray(nodes) ? nodes : []) {
    const name = String(node?.metadata?.name || node?.name || 'unknown')
    const rawLabels = node?.metadata?.labels ?? node?.labels
    const labels = rawLabels && typeof rawLabels === 'object' ? rawLabels : {}
    const conds = Array.isArray(node?.status?.conditions) ? node.status.conditions : null
    const readyCond = conds ? conds.find((c) => c.type === 'Ready') : null
    const isReady = readyCond ? readyCond.status === 'True' : node?.ready !== false
    const isUnschedulable = node?.spec?.unschedulable === true
    const reasons = []

    if (isUnschedulable) reasons.push('node_unschedulable')
    if (!isReady) reasons.push('node_not_ready')
    if (node?.privileged_only === true) reasons.push('privileged_container_forbidden')

    for (const [k, v] of reqEntries) {
      if (String(labels[k] ?? '') !== String(v)) {
        reasons.push(`missing_label:${k}=${v}`)
      }
    }

    if (workloadKind === 'crag_slot' && node?.sandbox_verified === false) {
      const key = 'missing_label:vm2api.org/crag-sandbox-verified=true'
      if (!reasons.includes(key)) reasons.push(key)
    }
    if (node?.egress_isolated === false) {
      const key = 'missing_label:vm2api.org/egress-isolated=true'
      if (!reasons.includes(key)) reasons.push(key)
    }

    reasons.sort()
    if (reasons.length === 0) {
      verifiedNodes.push({ name, labels })
    } else {
      rejectedNodes.push({ name, reasons })
    }
  }

  const ok = verifiedNodes.length > 0
  const unschedulableReason = ok
    ? null
    : rejectedNodes.length === 0
      ? 'no_worker_nodes_found'
      : `node_baseline_unverified:${[...new Set(rejectedNodes.flatMap((n) => n.reasons))].join(',')}`

  return {
    ok,
    schedulable: ok,
    unschedulable_reason: unschedulableReason,
    verified_nodes: verifiedNodes,
    rejected_nodes: rejectedNodes,
    required_labels: Object.fromEntries(reqEntries),
    enforced_container_policy: {
      privileged: false,
      allowPrivilegeEscalation: false,
      runAsNonRoot: true,
      dropCapabilities: ['ALL'],
      directEgressFallbackAllowed: false,
    },
  }
}
