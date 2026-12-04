/**
 * Canonical cluster-qualified target addressing & payload capability gates.
 *
 * Invariant (PRD AC #1, Design §调度边界):
 * Every CRAG slot and Gemini shard/account is identified by its full backend +
 * cluster + logical scope, never by bare slotId/shardId. Identically named
 * slots or shards on different K8S clusters or SSH nodes therefore have
 * disjoint target keys and cannot cross-route.
 */

export const SAFE_CLUSTER_ID_RE = /^[a-z0-9][a-z0-9-]{0,62}$/
export const SAFE_NAMESPACE_RE = /^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$/
export const SAFE_LOGICAL_ID_RE = /^[a-z0-9][a-z0-9-]{0,62}$/
export const SAFE_ACCOUNT_ID_RE = /^[A-Za-z0-9][A-Za-z0-9._-]{0,95}$/

export const CRAG_DEFAULT_TCP_PORT = 17880
export const GEMINI_DEFAULT_TCP_PORT = 17890
export const K8S_GATE_DEFAULT_PORT = 7791

export function assertClusterId(value, label = 'cluster_id') {
  const id = String(value || '').trim()
  if (!SAFE_CLUSTER_ID_RE.test(id)) {
    throw Object.assign(new Error(`invalid ${label}: must match ${SAFE_CLUSTER_ID_RE}`), {
      status: 400,
      code: 'invalid_cluster_id',
    })
  }
  return id
}

export function assertNamespace(value) {
  const ns = String(value || '').trim()
  if (!SAFE_NAMESPACE_RE.test(ns)) {
    throw Object.assign(new Error(`invalid namespace: must match ${SAFE_NAMESPACE_RE}`), {
      status: 400,
      code: 'invalid_namespace',
    })
  }
  return ns
}

export function assertLogicalId(value, label = 'logical_id') {
  const id = String(value || '').trim()
  if (!SAFE_LOGICAL_ID_RE.test(id)) {
    throw Object.assign(new Error(`invalid ${label}: must match ${SAFE_LOGICAL_ID_RE}`), {
      status: 400,
      code: 'invalid_logical_id',
    })
  }
  return id
}

export function assertAccountId(value) {
  const id = String(value || '').trim()
  if (!SAFE_ACCOUNT_ID_RE.test(id)) {
    throw Object.assign(new Error(`invalid account_id: must match ${SAFE_ACCOUNT_ID_RE}`), {
      status: 400,
      code: 'invalid_account_id',
    })
  }
  return id
}

export function cragSlotTargetKey(clusterId, slotId) {
  return `k8s:${assertClusterId(clusterId)}:crag:${assertLogicalId(slotId, 'slot_id')}`
}

export function geminiShardTargetKey(clusterId, shardId) {
  return `k8s:${assertClusterId(clusterId)}:gemini-shard:${assertLogicalId(shardId, 'shard_id')}`
}

export function geminiAccountTargetKey(clusterId, shardId, accountId) {
  return `k8s:${assertClusterId(clusterId)}:gemini:${assertLogicalId(shardId, 'shard_id')}:${assertAccountId(accountId)}`
}

export function sshSlotTargetKey(nodeId, slotId) {
  return `ssh:${String(nodeId || '').trim()}:${String(slotId || '').trim()}`
}

export function localSlotTargetKey(slotId) {
  return `local:${String(slotId || '').trim()}`
}

export function parseTargetKey(key) {
  const raw = String(key || '').trim()
  if (raw.startsWith('local:')) {
    const slotId = raw.slice('local:'.length)
    return slotId ? { backend: 'local', kind: 'crag_slot', slotId, key: raw } : null
  }
  if (raw.startsWith('ssh:')) {
    const parts = raw.split(':')
    if (parts.length !== 3 || !parts[1] || !parts[2]) return null
    return { backend: 'ssh', kind: 'crag_slot', nodeId: parts[1], slotId: parts[2], key: raw }
  }
  if (raw.startsWith('k8s:')) {
    const parts = raw.split(':')
    if (parts.length === 4 && parts[2] === 'crag') {
      return { backend: 'k8s', kind: 'crag_slot', clusterId: parts[1], slotId: parts[3], key: raw }
    }
    if (parts.length === 4 && parts[2] === 'gemini-shard') {
      return { backend: 'k8s', kind: 'gemini_shard', clusterId: parts[1], shardId: parts[3], key: raw }
    }
    if (parts.length === 5 && parts[2] === 'gemini') {
      return {
        backend: 'k8s',
        kind: 'gemini_account',
        clusterId: parts[1],
        shardId: parts[3],
        accountId: parts[4],
        key: raw,
      }
    }
  }
  return null
}

/**
 * Headless Service DNS for a single-pod StatefulSet replica 0 (`pod-0.svc.ns.svc.domain`).
 * Targets the exact pod directly without Service load-balancing across shards or slots.
 */
export function headlessPodDns({ workloadName, serviceName, namespace, serviceDomain = 'cluster.local', ordinal = 0 }) {
  return `${workloadName}-${ordinal}.${serviceName}.${namespace}.svc.${serviceDomain}`
}

export function cragWorkloadName(slotId) {
  return `vm2api-crag-${assertLogicalId(slotId, 'slot_id')}`
}

export function geminiWorkloadName(shardId) {
  return `vm2api-gemini-${assertLogicalId(shardId, 'shard_id')}`
}

/**
 * Operations that MUST be rejected when a new control plane talks to an older
 * kernel payload lacking the required capability handshake (implement.md §1).
 */
export const REQUIRED_PAYLOAD_CAPABILITIES = Object.freeze({
  k8s_gemini_tcp_dispatch: 'cluster_tcp_v1',
  crag_credentials_sync: 'crag_credentials_sync_v1',
  crag_slot_reset: 'crag_slot_reset_v1',
  crag_telemetry_apply: 'crag_telemetry_apply_v1',
})

export function checkPayloadOperationAllowed(operation, advertisedCapabilities = []) {
  const required = REQUIRED_PAYLOAD_CAPABILITIES[operation]
  if (!required) return { allowed: true, required: null }
  const caps = new Set(Array.isArray(advertisedCapabilities) ? advertisedCapabilities : [])
  if (caps.has(required)) return { allowed: true, required }
  return {
    allowed: false,
    required,
    code: 'payload_capability_unsupported',
    message: `target payload lacks required capability '${required}' for operation '${operation}'`,
  }
}
