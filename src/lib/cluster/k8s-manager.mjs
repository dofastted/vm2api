/**
 * K8sClusterManager — First-class Kubernetes cluster driver coexisting cleanly
 * with the SSH ClusterManager. Supports:
 * - Simultaneous management of an In-Cluster local K8S cluster + N External
 *   K8S clusters (each behind its own TLS-pinned `kin-k8s-gate`).
 * - Failure isolation: disconnecting one External Gate affects ONLY that
 *   cluster, never other K8S clusters or SSH nodes.
 * - Canonical cluster-qualified target addressing for CRAG slots and Gemini
 *   shard accounts (preventing cross-cluster collision of identically named
 *   slots or shards).
 * - D4 seat recovery fencing, D5 single-active control-plane gate, D6
 *   dedicated worker node baseline admission, and safe canary/rollback without
 *   concurrent dual-active seats.
 */

import crypto from 'node:crypto'
import {
  ExternalGateK8sClient,
  InClusterK8sClient,
  K8sClientError,
  normalizeCertSha256,
  probeK8sGateCert,
} from './k8s-client.mjs'
import { evaluateSeatRecovery, REQUIRED_NODE_BASELINE_LABELS } from './k8s-seat-fencing.mjs'
import {
  assertAccountId,
  assertClusterId,
  assertLogicalId,
  assertNamespace,
  CRAG_DEFAULT_TCP_PORT,
  cragSlotTargetKey,
  cragWorkloadName,
  GEMINI_DEFAULT_TCP_PORT,
  geminiAccountTargetKey,
  geminiShardTargetKey,
  geminiWorkloadName,
  headlessPodDns,
  K8S_GATE_DEFAULT_PORT,
} from './k8s-target.mjs'

export function newK8sToken() {
  return crypto.randomBytes(32).toString('hex')
}

export function parseK8sClusterInput(input = {}, { isUpdate = false } = {}) {
  const mode = String(input.mode || '').trim()
  if (!isUpdate && mode !== 'in_cluster' && mode !== 'external_gate') {
    throw new K8sClientError(400, 'invalid_cluster_mode', "mode must be 'in_cluster' or 'external_gate'")
  }
  const effectiveMode = mode || undefined
  const id = input.id !== undefined ? assertClusterId(input.id) : undefined
  const label = input.label !== undefined ? String(input.label || '').trim() : undefined
  if (!isUpdate && !label) {
    throw new K8sClientError(400, 'invalid_cluster_label', 'cluster label is required')
  }
  const namespace = input.namespace !== undefined ? assertNamespace(input.namespace) : isUpdate ? undefined : 'vm2api'
  const service_domain =
    input.service_domain !== undefined
      ? String(input.service_domain || 'cluster.local').trim()
      : isUpdate
        ? undefined
        : 'cluster.local'

  const out = {
    ...(id ? { id } : {}),
    ...(label !== undefined ? { label } : {}),
    ...(effectiveMode ? { mode: effectiveMode } : {}),
    ...(namespace !== undefined ? { namespace } : {}),
    ...(service_domain !== undefined ? { service_domain } : {}),
    ...(input.node_selector !== undefined ? { node_selector: input.node_selector } : {}),
  }

  if (effectiveMode === 'external_gate' || input.gate_address !== undefined || input.gate_cert_sha256 !== undefined) {
    if (input.gate_address !== undefined) {
      const addr = String(input.gate_address || '').trim()
      if (!addr) throw new K8sClientError(400, 'invalid_gate_address', 'gate_address is required for external_gate')
      out.gate_address = addr
    } else if (!isUpdate && effectiveMode === 'external_gate') {
      throw new K8sClientError(400, 'invalid_gate_address', 'gate_address is required for external_gate')
    }

    if (input.gate_port !== undefined) {
      const port = Number(input.gate_port)
      if (!Number.isInteger(port) || port < 1 || port > 65535) {
        throw new K8sClientError(400, 'invalid_gate_port', 'gate_port must be 1-65535')
      }
      out.gate_port = port
    } else if (!isUpdate && effectiveMode === 'external_gate') {
      out.gate_port = K8S_GATE_DEFAULT_PORT
    }

    if (input.gate_cert_sha256 !== undefined) {
      const pin = normalizeCertSha256(input.gate_cert_sha256)
      if (!pin)
        throw new K8sClientError(400, 'invalid_gate_cert_pin', 'gate_cert_sha256 must be a 64-hex SHA-256 fingerprint')
      out.gate_cert_sha256 = pin
    } else if (!isUpdate && effectiveMode === 'external_gate') {
      throw new K8sClientError(400, 'invalid_gate_cert_pin', 'gate_cert_sha256 is required for external_gate')
    }

    if (input.gate_admin_token !== undefined) {
      const tok = String(input.gate_admin_token || '').trim()
      if (tok.length < 32 || /\s/.test(tok)) {
        throw new K8sClientError(
          400,
          'invalid_gate_admin_token',
          'gate_admin_token must be at least 32 non-space characters',
        )
      }
      out.gate_admin_token = tok
    } else if (!isUpdate && effectiveMode === 'external_gate') {
      throw new K8sClientError(400, 'invalid_gate_admin_token', 'gate_admin_token is required for external_gate')
    }

    if (input.gate_dispatch_token !== undefined) {
      const tok = String(input.gate_dispatch_token || '').trim()
      if (tok.length < 32 || /\s/.test(tok)) {
        throw new K8sClientError(
          400,
          'invalid_gate_dispatch_token',
          'gate_dispatch_token must be at least 32 non-space characters',
        )
      }
      out.gate_dispatch_token = tok
    } else if (!isUpdate && effectiveMode === 'external_gate') {
      throw new K8sClientError(400, 'invalid_gate_dispatch_token', 'gate_dispatch_token is required for external_gate')
    }

    if (out.gate_admin_token && out.gate_dispatch_token && out.gate_admin_token === out.gate_dispatch_token) {
      throw new K8sClientError(
        400,
        'gate_tokens_must_be_distinct',
        'gate_admin_token and gate_dispatch_token must be distinct credentials',
      )
    }
  }

  if (effectiveMode === 'in_cluster' || input.in_cluster_api_url !== undefined) {
    if (input.in_cluster_api_url !== undefined) out.in_cluster_api_url = input.in_cluster_api_url || null
    if (input.in_cluster_sa_token_path !== undefined)
      out.in_cluster_sa_token_path = input.in_cluster_sa_token_path || null
    if (input.in_cluster_ca_path !== undefined) out.in_cluster_ca_path = input.in_cluster_ca_path || null
  }

  return out
}

export class K8sClusterManager {
  constructor({
    repo,
    controlPlaneFencer = null,
    getCragMaxConcurrency = null,
    clientFactory = null,
    logger = console,
    now = () => Date.now(),
  }) {
    this.repo = repo
    this.controlPlaneFencer = controlPlaneFencer
    this.getCragMaxConcurrency = getCragMaxConcurrency
    this._clientFactory = clientFactory
    this.logger = logger
    this.now = now
    this._healthCache = new Map() // clusterId -> { ok, checked_at, error, preflight }
    this._inflightByTarget = new Map() // targetKey -> count
  }

  _buildClient(cluster) {
    if (this._clientFactory) {
      return this._clientFactory(cluster, this.repo.getClusterSecrets(cluster.id))
    }
    if (cluster.mode === 'external_gate') {
      const secrets = this.repo.getClusterSecrets(cluster.id) || {}
      return new ExternalGateK8sClient({
        clusterId: cluster.id,
        namespace: cluster.namespace,
        gateAddress: cluster.gate_address,
        gatePort: cluster.gate_port,
        gateCertSha256: cluster.gate_cert_sha256,
        gateAdminToken: secrets.gateAdminToken,
        gateDispatchToken: secrets.gateDispatchToken,
      })
    }
    return new InClusterK8sClient({
      clusterId: cluster.id,
      namespace: cluster.namespace,
      serviceDomain: cluster.service_domain,
      apiUrl: cluster.in_cluster_api_url,
      saTokenPath: cluster.in_cluster_sa_token_path || undefined,
      caPath: cluster.in_cluster_ca_path || undefined,
      requiredNodeLabels: {
        ...REQUIRED_NODE_BASELINE_LABELS,
        ...(cluster.node_selector || {}),
      },
    })
  }

  client(clusterId) {
    const cluster = this.repo.getCluster(clusterId)
    if (!cluster) {
      throw new K8sClientError(404, 'k8s_cluster_not_found', `K8S cluster '${clusterId}' not found`)
    }
    if (cluster.status === 'revoked') {
      throw new K8sClientError(403, 'k8s_cluster_revoked', `K8S cluster '${clusterId}' has been revoked`)
    }
    return this._buildClient(cluster)
  }

  // --- Cluster Registry & Lifecycle ---

  list() {
    const workloads = this.repo.listWorkloads()
    const geminiAccounts = this.repo.listGeminiAccounts()
    return this.repo.listClusters().map((cluster) => {
      const cWorkloads = workloads.filter((w) => w.cluster_id === cluster.id)
      const cAccounts = geminiAccounts.filter((a) => a.cluster_id === cluster.id)
      return {
        ...cluster,
        health: this._healthCache.get(cluster.id) || null,
        counts: {
          crag_slots: cWorkloads.filter((w) => w.kind === 'crag_slot').length,
          gemini_shards: cWorkloads.filter((w) => w.kind === 'gemini_shard').length,
          gemini_accounts: cAccounts.length,
          unschedulable:
            cWorkloads.filter((w) => w.seat_state === 'unschedulable' || w.seat_state === 'recovery_paused').length +
            cAccounts.filter((a) => a.seat_state === 'unschedulable' || a.seat_state === 'recovery_paused').length,
        },
      }
    })
  }

  get(clusterId) {
    const cluster = this.repo.getCluster(clusterId)
    if (!cluster) {
      throw new K8sClientError(404, 'k8s_cluster_not_found', `K8S cluster '${clusterId}' not found`)
    }
    return {
      ...cluster,
      health: this._healthCache.get(cluster.id) || null,
      workloads: this.repo.listWorkloads({ clusterId }),
      gemini_accounts: this.repo.listGeminiAccounts({ clusterId }),
    }
  }

  async probe(input = {}) {
    const mode = String(input.mode || 'external_gate').trim()
    if (mode === 'external_gate') {
      const host = String(input.gate_address || '').trim()
      const port = Number(input.gate_port || K8S_GATE_DEFAULT_PORT)
      if (!host) throw new K8sClientError(400, 'invalid_gate_address', 'gate_address is required')
      return probeK8sGateCert({ host, port })
    }
    const client = new InClusterK8sClient({
      clusterId: input.id || 'probe-in-cluster',
      namespace: input.namespace || 'vm2api',
      apiUrl: input.in_cluster_api_url || null,
      saTokenPath: input.in_cluster_sa_token_path || undefined,
      caPath: input.in_cluster_ca_path || undefined,
    })
    return client.health()
  }

  add(input = {}) {
    const parsed = parseK8sClusterInput(input, { isUpdate: false })
    const id = parsed.id || `k8s-${crypto.randomBytes(4).toString('hex')}`
    if (this.repo.getCluster(id)) {
      throw new K8sClientError(409, 'k8s_cluster_exists', `K8S cluster '${id}' already exists`)
    }
    return this.repo.insertCluster({ ...parsed, id }, new Date(this.now()).toISOString())
  }

  update(clusterId, input = {}) {
    if (!this.repo.getCluster(clusterId)) {
      throw new K8sClientError(404, 'k8s_cluster_not_found', `K8S cluster '${clusterId}' not found`)
    }
    const parsed = parseK8sClusterInput(input, { isUpdate: true })
    return this.repo.updateCluster(clusterId, parsed, new Date(this.now()).toISOString())
  }

  async checkHealth(clusterId) {
    const cluster = this.repo.getCluster(clusterId)
    if (!cluster) {
      throw new K8sClientError(404, 'k8s_cluster_not_found', `K8S cluster '${clusterId}' not found`)
    }
    const checkedAt = new Date(this.now()).toISOString()
    if (cluster.status === 'revoked') {
      const snap = { ok: false, checked_at: checkedAt, error_code: 'k8s_cluster_revoked', error: 'cluster revoked' }
      this._healthCache.set(clusterId, snap)
      return snap
    }
    try {
      const client = this._buildClient(cluster)
      const data = await client.health()
      const snap = { ok: Boolean(data?.kube_reachable !== false), checked_at: checkedAt, data, error: null }
      this._healthCache.set(clusterId, snap)
      return snap
    } catch (err) {
      const snap = {
        ok: false,
        checked_at: checkedAt,
        error_code: err?.code || 'k8s_health_failed',
        error: err?.message || String(err),
      }
      this._healthCache.set(clusterId, snap)
      return snap
    }
  }

  async preflight(clusterId) {
    const client = this.client(clusterId)
    const raw = await client.preflightNodes()
    const cached = this._healthCache.get(clusterId) || {}
    this._healthCache.set(clusterId, {
      ...cached,
      checked_at: new Date(this.now()).toISOString(),
      preflight: raw,
    })
    return raw
  }

  async drainCluster(clusterId) {
    const cluster = this.repo.getCluster(clusterId)
    if (!cluster) throw new K8sClientError(404, 'k8s_cluster_not_found', `K8S cluster '${clusterId}' not found`)
    const updated = this.repo.setClusterStatus(clusterId, 'draining', new Date(this.now()).toISOString())
    const workloads = this.repo.listWorkloads({ clusterId })
    for (const w of workloads) {
      this.repo.upsertWorkload({ ...w, desired_state: 'draining' }, new Date(this.now()).toISOString())
    }
    return { cluster: updated, draining_workloads: workloads.length }
  }

  async revokeCluster(clusterId) {
    const cluster = this.repo.getCluster(clusterId)
    if (!cluster) throw new K8sClientError(404, 'k8s_cluster_not_found', `K8S cluster '${clusterId}' not found`)
    const nowIso = new Date(this.now()).toISOString()
    // Clear credentials on revoke so control plane cannot dial revoked cluster.
    const updated = this.repo.updateCluster(
      clusterId,
      { status: 'revoked', gate_admin_token: null, gate_dispatch_token: null },
      nowIso,
    )
    this._healthCache.set(clusterId, {
      ok: false,
      checked_at: nowIso,
      error_code: 'k8s_cluster_revoked',
      error: 'cluster access revoked',
    })
    return updated
  }

  removeCluster(clusterId) {
    const workloads = this.repo.listWorkloads({ clusterId })
    const accounts = this.repo.listGeminiAccounts({ clusterId })
    if (workloads.length > 0 || accounts.length > 0) {
      throw new K8sClientError(
        409,
        'k8s_cluster_has_workloads',
        'drain and remove all workloads/accounts before deleting this K8S cluster',
      )
    }
    this._healthCache.delete(clusterId)
    return this.repo.removeCluster(clusterId)
  }

  // --- CRAG Single-Slot Workloads (1 slot = 1 Pod) ---

  async reconcileCragSlot(clusterId, slotId, spec = {}) {
    const cluster = this.repo.getCluster(clusterId)
    if (!cluster) throw new K8sClientError(404, 'k8s_cluster_not_found', `K8S cluster '${clusterId}' not found`)
    if (cluster.status !== 'active') {
      throw new K8sClientError(409, 'k8s_cluster_not_active', `K8S cluster '${clusterId}' is ${cluster.status}`)
    }
    const id = assertLogicalId(slotId, 'slot_id')
    const key = cragSlotTargetKey(clusterId, id)
    const ns = assertNamespace(spec.namespace || cluster.namespace)
    const existing = this.repo.getWorkload(key)
    const existingSecrets = existing ? this.repo.getWorkloadSecrets(key) : null
    const internalToken = spec.internal_token || existingSecrets?.internalToken || newK8sToken()
    const port = Number(spec.port || existing?.port || CRAG_DEFAULT_TCP_PORT)
    const workloadName = cragWorkloadName(id)
    const nowIso = new Date(this.now()).toISOString()

    const client = this.client(clusterId)
    let reconciled
    try {
      reconciled = await client.reconcileCragSlot(id, { ...spec, port, namespace: ns })
    } catch (err) {
      if (err?.code === 'node_baseline_unverified') {
        // Persist unschedulable state + explicit reason per D6 (never relax policy!).
        const saved = this.repo.upsertWorkload(
          {
            id: key,
            cluster_id: clusterId,
            kind: 'crag_slot',
            logical_id: id,
            namespace: ns,
            workload_name: workloadName,
            service_name: workloadName,
            port,
            internal_token: internalToken,
            desired_state: 'running',
            seat_state: 'unschedulable',
            seat_pause_reason: err.message || 'node_baseline_unverified',
            license_valid: spec.license_valid ?? existing?.license_valid ?? true,
            machine_id_hash: spec.machine_id_hash ?? existing?.machine_id_hash ?? null,
            enabled: spec.enabled ?? existing?.enabled ?? true,
            config: {
              ...(existing?.config || {}),
              ...(spec.config || {}),
              proxy_id: spec.proxy_id ?? existing?.config?.proxy_id ?? null,
            },
          },
          nowIso,
        )
        return { ok: false, unschedulable: true, reason: saved.seat_pause_reason, workload: saved }
      }
      throw err
    }

    const saved = this.repo.upsertWorkload(
      {
        id: key,
        cluster_id: clusterId,
        kind: 'crag_slot',
        logical_id: id,
        namespace: ns,
        workload_name: reconciled.workload_name || workloadName,
        service_name: reconciled.service_name || workloadName,
        port: reconciled.endpoint_port || port,
        internal_token: internalToken,
        desired_state: 'running',
        seat_state: existing && !existing.enabled ? 'manual_paused' : 'active',
        seat_pause_reason: existing && !existing.enabled ? 'admin_disabled' : null,
        active_pod_uid: reconciled.pod_uid || existing?.active_pod_uid || null,
        active_node_name: reconciled.node_name || existing?.active_node_name || null,
        endpoint_host:
          reconciled.endpoint_host ||
          headlessPodDns({
            workloadName,
            serviceName: workloadName,
            namespace: ns,
            serviceDomain: cluster.service_domain,
          }),
        license_valid: spec.license_valid ?? existing?.license_valid ?? true,
        machine_id_hash: spec.machine_id_hash ?? existing?.machine_id_hash ?? null,
        enabled: spec.enabled ?? existing?.enabled ?? true,
        config: {
          ...(existing?.config || {}),
          ...(spec.config || {}),
          proxy_id: spec.proxy_id ?? existing?.config?.proxy_id ?? null,
        },
      },
      nowIso,
    )
    return { ok: true, created: Boolean(reconciled.created), updated: Boolean(reconciled.updated), workload: saved }
  }

  /**
   * D4 seat recovery check on same-cluster node change for a CRAG slot.
   */
  async evaluateCragSlotRecovery(
    clusterId,
    slotId,
    {
      candidatePodUid,
      candidateNodeName = null,
      candidateEndpointHost = null,
      licenseValid,
      deviceBindingValid = true,
      isolationProof = null,
    } = {},
  ) {
    const key = cragSlotTargetKey(clusterId, slotId)
    const workload = this.repo.getWorkload(key)
    if (!workload) throw new K8sClientError(404, 'k8s_workload_not_found', `CRAG slot ${key} not found`)

    let proof = isolationProof
    if (!proof && workload.active_pod_uid && workload.active_pod_uid !== candidatePodUid) {
      proof = await this.client(clusterId).checkIsolationProof('crag-slot', slotId, {
        previousPodUid: workload.active_pod_uid,
        previousNodeName: workload.active_node_name || '',
        namespace: workload.namespace,
      })
    }
    const decision = evaluateSeatRecovery({
      existingPodUid: workload.active_pod_uid,
      candidatePodUid,
      isolationProof: proof,
      licenseValid: licenseValid !== undefined ? licenseValid : workload.license_valid,
      deviceBindingValid,
      manualPaused: workload.seat_state === 'manual_paused',
      enabled: workload.enabled,
    })

    const updated = this.repo.updateWorkloadSeat(
      key,
      {
        seat_state: decision.seatState,
        seat_pause_reason: decision.reason,
        active_pod_uid: decision.activePodUid,
        active_node_name: decision.allowDispatch
          ? (candidateNodeName ?? workload.active_node_name)
          : workload.active_node_name,
        endpoint_host: decision.allowDispatch
          ? (candidateEndpointHost ?? workload.endpoint_host)
          : workload.endpoint_host,
        license_valid: licenseValid !== undefined ? licenseValid : workload.license_valid,
      },
      new Date(this.now()).toISOString(),
    )
    return { decision, workload: updated }
  }

  async drainCragSlot(clusterId, slotId) {
    const key = cragSlotTargetKey(clusterId, slotId)
    const workload = this.repo.getWorkload(key)
    if (!workload) throw new K8sClientError(404, 'k8s_workload_not_found', `CRAG slot ${key} not found`)
    const nowIso = new Date(this.now()).toISOString()
    this.repo.upsertWorkload({ ...workload, desired_state: 'draining' }, nowIso)
    const result = await this.client(clusterId).drainCragSlot(slotId, { namespace: workload.namespace })
    return { ...result, target_key: key }
  }

  async removeCragSlot(clusterId, slotId) {
    const key = cragSlotTargetKey(clusterId, slotId)
    const workload = this.repo.getWorkload(key)
    if (!workload) throw new K8sClientError(404, 'k8s_workload_not_found', `CRAG slot ${key} not found`)
    try {
      await this.client(clusterId).deleteCragSlot(slotId, { namespace: workload.namespace })
    } catch (err) {
      if (err?.code !== 'k8s_cluster_revoked') throw err
    }
    this.repo.removeWorkload(key)
    return { deleted: true, target_key: key }
  }

  // --- Gemini StatefulSet Shards & Per-Account Pool Bindings ---

  async reconcileGeminiShard(clusterId, shardId, spec = {}) {
    const cluster = this.repo.getCluster(clusterId)
    if (!cluster) throw new K8sClientError(404, 'k8s_cluster_not_found', `K8S cluster '${clusterId}' not found`)
    if (cluster.status !== 'active') {
      throw new K8sClientError(409, 'k8s_cluster_not_active', `K8S cluster '${clusterId}' is ${cluster.status}`)
    }
    const id = assertLogicalId(shardId, 'shard_id')
    const key = geminiShardTargetKey(clusterId, id)
    const ns = assertNamespace(spec.namespace || cluster.namespace)
    const existing = this.repo.getWorkload(key)
    const existingSecrets = existing ? this.repo.getWorkloadSecrets(key) : null
    const internalToken = spec.internal_token || existingSecrets?.internalToken || newK8sToken()
    const port = Number(spec.port || existing?.port || GEMINI_DEFAULT_TCP_PORT)
    const workloadName = geminiWorkloadName(id)
    const nowIso = new Date(this.now()).toISOString()

    const client = this.client(clusterId)
    let reconciled
    try {
      reconciled = await client.reconcileGeminiShard(id, { ...spec, port, namespace: ns })
    } catch (err) {
      if (err?.code === 'node_baseline_unverified') {
        const saved = this.repo.upsertWorkload(
          {
            id: key,
            cluster_id: clusterId,
            kind: 'gemini_shard',
            logical_id: id,
            namespace: ns,
            workload_name: workloadName,
            service_name: workloadName,
            port,
            internal_token: internalToken,
            desired_state: 'running',
            seat_state: 'unschedulable',
            seat_pause_reason: err.message || 'node_baseline_unverified',
            license_valid: spec.license_valid ?? existing?.license_valid ?? true,
            enabled: spec.enabled ?? existing?.enabled ?? true,
            config: { ...(existing?.config || {}), ...(spec.config || {}) },
          },
          nowIso,
        )
        return { ok: false, unschedulable: true, reason: saved.seat_pause_reason, workload: saved }
      }
      throw err
    }

    const saved = this.repo.upsertWorkload(
      {
        id: key,
        cluster_id: clusterId,
        kind: 'gemini_shard',
        logical_id: id,
        namespace: ns,
        workload_name: reconciled.workload_name || workloadName,
        service_name: reconciled.service_name || workloadName,
        port: reconciled.endpoint_port || port,
        internal_token: internalToken,
        desired_state: 'running',
        seat_state: existing && !existing.enabled ? 'manual_paused' : 'active',
        seat_pause_reason: existing && !existing.enabled ? 'admin_disabled' : null,
        active_pod_uid: reconciled.pod_uid || existing?.active_pod_uid || null,
        active_node_name: reconciled.node_name || existing?.active_node_name || null,
        endpoint_host:
          reconciled.endpoint_host ||
          headlessPodDns({
            workloadName,
            serviceName: workloadName,
            namespace: ns,
            serviceDomain: cluster.service_domain,
          }),
        license_valid: spec.license_valid ?? existing?.license_valid ?? true,
        enabled: spec.enabled ?? existing?.enabled ?? true,
        config: { ...(existing?.config || {}), ...(spec.config || {}) },
      },
      nowIso,
    )
    return { ok: true, created: Boolean(reconciled.created), updated: Boolean(reconciled.updated), workload: saved }
  }

  upsertGeminiAccount(clusterId, shardId, input = {}) {
    const cid = assertClusterId(clusterId)
    const sid = assertLogicalId(shardId, 'shard_id')
    const aid = assertAccountId(input.account_id)
    const shard = this.repo.getWorkload(geminiShardTargetKey(cid, sid))
    if (!shard) {
      throw new K8sClientError(404, 'k8s_gemini_shard_not_found', `Gemini shard ${cid}/${sid} not found`)
    }
    const id = geminiAccountTargetKey(cid, sid, aid)
    return this.repo.upsertGeminiAccount(
      {
        id,
        cluster_id: cid,
        shard_id: sid,
        account_id: aid,
        label: input.label ?? `${cid}/${sid}/${aid}`,
        proxy_id: input.proxy_id ?? null,
        proxy_sha256: input.proxy_sha256 ?? null,
        seat_state: input.seat_state ?? (input.enabled === false ? 'manual_paused' : 'active'),
        seat_pause_reason: input.seat_pause_reason ?? (input.enabled === false ? 'admin_disabled' : null),
        license_valid: input.license_valid ?? true,
        enabled: input.enabled ?? true,
        active_pod_uid: input.active_pod_uid ?? shard.active_pod_uid ?? null,
        models: Array.isArray(input.models) ? input.models : [],
      },
      new Date(this.now()).toISOString(),
    )
  }

  setGeminiAccountEnabled(targetKey, enabled) {
    const updated = this.repo.setGeminiAccountEnabled(targetKey, Boolean(enabled), new Date(this.now()).toISOString())
    if (!updated) throw new K8sClientError(404, 'k8s_gemini_account_not_found', `Gemini account ${targetKey} not found`)
    return updated
  }

  removeGeminiAccount(targetKey) {
    return this.repo.removeGeminiAccount(targetKey)
  }

  listGeminiAccounts(filter = {}) {
    return this.repo.listGeminiAccounts(filter)
  }

  /**
   * D4 per-account recovery evaluation for a Gemini shard on node/Pod change.
   * Each account is evaluated independently: an invalid license on account A
   * pauses ONLY account A while other valid accounts on the same shard stay active!
   */
  async evaluateGeminiShardRecovery(
    clusterId,
    shardId,
    {
      candidatePodUid,
      candidateNodeName = null,
      candidateEndpointHost = null,
      accountLicenses = {},
      isolationProof = null,
    } = {},
  ) {
    const shardKey = geminiShardTargetKey(clusterId, shardId)
    const shard = this.repo.getWorkload(shardKey)
    if (!shard) throw new K8sClientError(404, 'k8s_gemini_shard_not_found', `Gemini shard ${shardKey} not found`)

    let proof = isolationProof
    if (!proof && shard.active_pod_uid && shard.active_pod_uid !== candidatePodUid) {
      proof = await this.client(clusterId).checkIsolationProof('gemini-shard', shardId, {
        previousPodUid: shard.active_pod_uid,
        previousNodeName: shard.active_node_name || '',
        namespace: shard.namespace,
      })
    }
    const nowIso = new Date(this.now()).toISOString()
    const accounts = this.repo.listGeminiAccounts({ clusterId, shardId })
    const results = []
    let anyActive = false

    for (const acc of accounts) {
      const override = accountLicenses[acc.account_id]
      const licenseValid =
        override && typeof override === 'object'
          ? override.licenseValid !== false
          : typeof override === 'boolean'
            ? override
            : acc.license_valid
      const deviceBindingValid =
        override && typeof override === 'object' && override.deviceBindingValid !== undefined
          ? Boolean(override.deviceBindingValid)
          : true

      const decision = evaluateSeatRecovery({
        existingPodUid: acc.active_pod_uid || shard.active_pod_uid,
        candidatePodUid,
        isolationProof: proof,
        licenseValid,
        deviceBindingValid,
        manualPaused: acc.seat_state === 'manual_paused',
        enabled: acc.enabled,
      })
      if (decision.allowDispatch) anyActive = true
      const updatedAcc = this.repo.updateGeminiAccountSeat(
        acc.id,
        {
          seat_state: decision.seatState,
          seat_pause_reason: decision.reason,
          active_pod_uid: decision.activePodUid,
          license_valid: licenseValid,
        },
        nowIso,
      )
      results.push({ account: updatedAcc, decision })
    }

    const shardDecision = evaluateSeatRecovery({
      existingPodUid: shard.active_pod_uid,
      candidatePodUid,
      isolationProof: proof,
      licenseValid: anyActive || accounts.length === 0 ? shard.license_valid : false,
      manualPaused: shard.seat_state === 'manual_paused',
      enabled: shard.enabled,
    })

    const updatedShard = this.repo.updateWorkloadSeat(
      shardKey,
      {
        seat_state: anyActive ? 'active' : shardDecision.seatState,
        seat_pause_reason: anyActive ? null : shardDecision.reason,
        active_pod_uid: anyActive ? candidatePodUid : shardDecision.activePodUid,
        active_node_name: anyActive ? (candidateNodeName ?? shard.active_node_name) : shard.active_node_name,
        endpoint_host: anyActive ? (candidateEndpointHost ?? shard.endpoint_host) : shard.endpoint_host,
      },
      nowIso,
    )

    return { shard: updatedShard, accounts: results, isolationProof: proof }
  }

  async drainGeminiShard(clusterId, shardId) {
    const key = geminiShardTargetKey(clusterId, shardId)
    const shard = this.repo.getWorkload(key)
    if (!shard) throw new K8sClientError(404, 'k8s_gemini_shard_not_found', `Gemini shard ${key} not found`)
    this.repo.upsertWorkload({ ...shard, desired_state: 'draining' }, new Date(this.now()).toISOString())
    const result = await this.client(clusterId).drainGeminiShard(shardId, { namespace: shard.namespace })
    return { ...result, target_key: key }
  }

  async removeGeminiShard(clusterId, shardId) {
    const key = geminiShardTargetKey(clusterId, shardId)
    const shard = this.repo.getWorkload(key)
    if (!shard) throw new K8sClientError(404, 'k8s_gemini_shard_not_found', `Gemini shard ${key} not found`)
    for (const acc of this.repo.listGeminiAccounts({ clusterId, shardId })) {
      this.repo.removeGeminiAccount(acc.id)
    }
    try {
      await this.client(clusterId).deleteGeminiShard(shardId, { namespace: shard.namespace })
    } catch (err) {
      if (err?.code !== 'k8s_cluster_revoked') throw err
    }
    this.repo.removeWorkload(key)
    return { deleted: true, target_key: key }
  }

  // --- Unified Data-Plane Dispatch (CRAG Slots & Gemini Shard Accounts) ---

  isCragSlotLicensed(targetKey) {
    const workload = this.repo.getWorkload(targetKey)
    return workload?.kind === 'crag_slot' && workload.license_valid
  }

  _assertWorkloadDispatchable(cluster, workload, { requestId = null } = {}) {
    if (this.controlPlaneFencer) {
      this.controlPlaneFencer.assertDispatchAllowed(requestId)
    }
    if (!cluster || cluster.status !== 'active') {
      throw new K8sClientError(
        503,
        'k8s_cluster_unavailable',
        `K8S cluster '${cluster?.id || 'unknown'}' is not active`,
      )
    }
    if (!workload || !workload.enabled || workload.desired_state !== 'running') {
      throw new K8sClientError(
        503,
        'k8s_workload_draining',
        `workload '${workload?.id || 'unknown'}' is not accepting traffic`,
      )
    }
    if (workload.seat_state !== 'active') {
      throw new K8sClientError(
        503,
        'k8s_seat_paused',
        `workload '${workload.id}' paused (${workload.seat_state}: ${workload.seat_pause_reason || 'unknown'})`,
        { seatState: workload.seat_state, seatPauseReason: workload.seat_pause_reason },
      )
    }
  }

  _beginDispatchTurn(targetKey, targetType, requestId, maxConcurrency, busyCode) {
    const fencer = requestId ? this.controlPlaneFencer : null
    if (fencer) {
      fencer.assertDispatchAllowed(requestId)
      const limit = Number.isSafeInteger(maxConcurrency) && maxConcurrency > 0 ? maxConcurrency : 1
      if (this.inflightCount(targetKey) >= limit) {
        throw new K8sClientError(503, busyCode, 'Kubernetes inference target has no free capacity')
      }
    }
    fencer?.beginTurn({ requestId, targetType, targetKey })
    this._inflightByTarget.set(targetKey, (this._inflightByTarget.get(targetKey) || 0) + 1)
    let settled = false
    return {
      assertAllowed: fencer ? () => fencer.assertDispatchAllowed() : null,
      commit: () => {
        if (fencer && !fencer.commitTurn(requestId)) throw fencer.dispatchUnavailable()
      },
      complete: (options) => {
        if (settled) return { shouldMeter: false }
        settled = true
        try {
          const result = fencer?.completeTurn(requestId, options) ?? {
            settled: true,
            shouldMeter: !options?.aborted && !options?.uncertain,
          }
          // Swap local occupancy for persisted occupancy only after the ledger acknowledges the transition.
          if (result.settled) {
            const remaining = this._inflightByTarget.get(targetKey) - 1
            if (remaining > 0) this._inflightByTarget.set(targetKey, remaining)
            else this._inflightByTarget.delete(targetKey)
          }
          return result
        } catch (err) {
          this.logger.warn('[k8s-fencing] turn settlement failed:', err?.code || err?.name)
          return { shouldMeter: false }
        }
      },
    }
  }

  beginGeminiTurn(targetKey, requestId, maxConcurrency) {
    this.controlPlaneFencer?.assertDispatchAllowed()
    return this._beginDispatchTurn(targetKey, 'gemini_account', requestId, maxConcurrency, 'gemini_operation_busy')
  }

  /**
   * Dispatch an HTTP/SSE request to a specific cluster-qualified CRAG slot.
   * Uses direct TCP to the Pod's Headless DNS/IP for `in_cluster`, or a fresh
   * pinned-TLS Gate stream for `external_gate`.
   */
  async dispatchCragSlotRequest(
    targetKey,
    {
      method = 'POST',
      subpath = '/internal/v1/messages',
      headers = {},
      body = null,
      signal = null,
      timeoutMs = 180_000,
      timeoutMode = 'first-byte',
      requestId = null,
      vmId,
      onRequestStarted = null,
      onTurn = null,
    } = {},
  ) {
    const workload = this.repo.getWorkload(targetKey)
    if (!workload || workload.kind !== 'crag_slot') {
      throw new K8sClientError(404, 'k8s_crag_slot_not_found', `CRAG slot '${targetKey}' not found`)
    }
    if (subpath === '/internal/v1/messages' && !workload.license_valid) {
      throw new K8sClientError(403, 'license_required', 'Kubernetes CRAG slot has no verified license')
    }
    const cluster = this.repo.getCluster(workload.cluster_id)
    this._assertWorkloadDispatchable(cluster, workload, { requestId })
    const secrets = this.repo.getWorkloadSecrets(targetKey)
    if (!secrets?.internalToken) {
      throw new K8sClientError(500, 'worker_token_missing', `internal token missing for ${targetKey}`)
    }

    const client = this._buildClient(cluster)
    const inference = method === 'POST' && subpath === '/internal/v1/messages'
    if (inference && this.controlPlaneFencer && !requestId) {
      throw new K8sClientError(400, 'request_id_required', 'Kubernetes inference requires a worker request ID')
    }
    const turn = inference
      ? this._beginDispatchTurn(targetKey, 'crag_slot', requestId, this.getCragMaxConcurrency?.(vmId), 'slot_busy')
      : null
    const dispatch = (options) =>
      client.dispatchStream({
        kind: 'crag',
        targetId: workload.logical_id,
        namespace: workload.namespace,
        endpointHost:
          workload.endpoint_host ||
          headlessPodDns({
            workloadName: workload.workload_name,
            serviceName: workload.service_name,
            namespace: workload.namespace,
            serviceDomain: cluster.service_domain,
          }),
        endpointPort: workload.port,
        ...options,
        internalToken: secrets.internalToken,
      })
    let submitted = false
    const complete = ({ aborted = false, uncertain = false } = {}) => {
      const result = turn.complete({ aborted, uncertain })
      if (uncertain && requestId && result.settled) {
        // A cancel acknowledgement does not prove the kernel has released the turn.
        void dispatch({
          method: 'POST',
          subpath: '/internal/v1/cancel',
          body: { request_id: requestId },
          timeoutMs: 3000,
          timeoutMode: 'overall',
        }).then(
          (res) => res.destroy(),
          (err) => {
            this.logger.warn('[k8s-fencing] CRAG cancellation failed:', err?.code || err?.name)
          },
        )
      }
      return result
    }
    const onSubmitted = () => {
      submitted = true
      onRequestStarted?.()
    }
    try {
      const res = await dispatch({
        subpath,
        method,
        headers,
        body,
        timeoutMs,
        timeoutMode,
        signal,
        onRequestStarted: turn ? onSubmitted : onRequestStarted,
        beforeSend: turn?.assertAllowed,
      })
      if (!turn) return res
      submitted = true
      try {
        turn.commit()
        if (onTurn) onTurn({ complete })
        else
          res.once('close', () => {
            if (this.controlPlaneFencer) complete({ uncertain: true })
            else complete({ aborted: !res.complete || res.statusCode < 200 || res.statusCode >= 300 })
          })
      } catch (err) {
        res.destroy()
        throw err
      }
      return res
    } catch (err) {
      if (turn) complete({ aborted: true, uncertain: submitted })
      throw err
    }
  }

  /**
   * Resolve a K8S Gemini account (`k8s:<clusterId>:<shardId>:<accountId>`) into
   * a `direct-client.mjs` target descriptor (`transport: 'tcp'` or `'k8s_gate'`).
   * Never leaks `gateAdminToken`.
   */
  resolveGeminiDirectTarget(targetKey, { requestId = null } = {}) {
    const account = this.repo.getGeminiAccount(targetKey)
    if (!account) return null
    const shardKey = geminiShardTargetKey(account.cluster_id, account.shard_id)
    const shard = this.repo.getWorkload(shardKey)
    const cluster = this.repo.getCluster(account.cluster_id)
    this._assertWorkloadDispatchable(cluster, shard, { requestId })
    if (!account.enabled || account.seat_state !== 'active') {
      throw new K8sClientError(
        503,
        'k8s_gemini_account_paused',
        `Gemini account '${targetKey}' paused (${account.seat_state}: ${account.seat_pause_reason || 'unknown'})`,
        { seatState: account.seat_state, seatPauseReason: account.seat_pause_reason },
      )
    }
    const shardSecrets = this.repo.getWorkloadSecrets(shardKey)
    if (!shardSecrets?.internalToken) {
      throw new K8sClientError(500, 'gemini_shard_token_missing', `internal token missing for shard ${shardKey}`)
    }
    const base = {
      direct: true,
      cluster_id: cluster.id,
      shard_id: account.shard_id,
      account_id: account.account_id,
      target_key: account.id,
      token: shardSecrets.internalToken,
      message_path: `/internal/v1/accounts/${encodeURIComponent(account.account_id)}/messages`,
      cancel_path: `/internal/v1/accounts/${encodeURIComponent(account.account_id)}/cancel`,
      capabilities: [
        'cluster_tcp_v1',
        'internal_wire_protocol_v1',
        'internal_gemini_wire_v1',
        'internal_anthropic_wire_v1',
        'provider_result_v2',
      ],
      ttl_ms: 15_000,
    }
    if (cluster.mode === 'external_gate') {
      const cSecrets = this.repo.getClusterSecrets(cluster.id) || {}
      if (!cSecrets.gateDispatchToken) {
        throw new K8sClientError(503, 'gate_dispatch_token_missing', `dispatch token missing for cluster ${cluster.id}`)
      }
      return {
        ...base,
        transport: 'k8s_gate',
        gate_address: cluster.gate_address,
        gate_port: cluster.gate_port,
        gate_cert_sha256: cluster.gate_cert_sha256,
        gate_dispatch_token: cSecrets.gateDispatchToken,
        namespace: shard.namespace,
      }
    }
    return {
      ...base,
      transport: 'tcp',
      host:
        shard.endpoint_host ||
        headlessPodDns({
          workloadName: shard.workload_name,
          serviceName: shard.service_name,
          namespace: shard.namespace,
          serviceDomain: cluster.service_domain,
        }),
      port: shard.port,
    }
  }

  /**
   * List Gemini accounts in the shape consumed by `GeminiScheduler` so K8S
   * shard accounts participate seamlessly alongside host-local accounts.
   */
  listSchedulableGeminiEnvironments() {
    const clusters = new Map(this.repo.listClusters().map((c) => [c.id, c]))
    const shards = new Map(this.repo.listWorkloads({ kind: 'gemini_shard' }).map((w) => [w.id, w]))
    return this.repo.listGeminiAccounts().map((acc) => {
      const cluster = clusters.get(acc.cluster_id)
      const shard = shards.get(geminiShardTargetKey(acc.cluster_id, acc.shard_id))
      const schedulable =
        Boolean(cluster && cluster.status === 'active') &&
        Boolean(shard && shard.enabled && shard.desired_state === 'running' && shard.seat_state === 'active') &&
        Boolean(acc.enabled && acc.seat_state === 'active')
      const blockReason =
        !cluster || cluster.status !== 'active'
          ? `cluster_${cluster?.status || 'missing'}`
          : !shard || shard.seat_state !== 'active'
            ? shard?.seat_pause_reason || shard?.seat_state || 'shard_missing'
            : !acc.enabled
              ? 'admin_disabled'
              : acc.seat_state !== 'active'
                ? acc.seat_pause_reason || acc.seat_state
                : null
      return {
        id: acc.id,
        name: acc.label || `${acc.cluster_id}/${acc.shard_id}/${acc.account_id}`,
        placement_kind: 'k8s',
        k8s_cluster_id: acc.cluster_id,
        k8s_shard_id: acc.shard_id,
        k8s_account_id: acc.account_id,
        auth_type: 'oauth',
        auth_status: 'authorized',
        proxy_id: acc.proxy_id,
        proxy_sha256: acc.proxy_sha256,
        enabled: acc.enabled,
        schedulable,
        seat_state: acc.seat_state,
        seat_pause_reason: blockReason,
        models: acc.models,
        runtime_ready: schedulable,
      }
    })
  }

  inflightCount(targetKey) {
    const local = this._inflightByTarget.get(targetKey) || 0
    const conservative = this.controlPlaneFencer?.conservativeOccupancy(targetKey) || 0
    return local + conservative
  }

  /**
   * Safe Canary Switch / Rollback (PRD AC #9, Design §故障与兼容):
   * Strictly enforces: stop new dispatch -> drain in-flight -> verify old
   * instance isolated -> activate target. NEVER activates two instances holding
   * the same seat simultaneously.
   */
  async executeSafeSeatSwitch({
    sourceTargetKey,
    stopSourceDispatch,
    waitSourceDrained,
    verifySourceIsolated,
    activateDestination,
  }) {
    // 1. Stop new dispatch on source.
    await stopSourceDispatch()
    // 2. Wait for source in-flight to reach 0.
    const drained = await waitSourceDrained()
    if (!drained) {
      throw new K8sClientError(409, 'seat_drain_incomplete', `source ${sourceTargetKey} still has in-flight turns`)
    }
    // 3. Verify affirmative isolation proof of old instance.
    const proof = await verifySourceIsolated()
    if (!proof || proof.isolated !== true || proof.proof_type === 'node_heartbeat_timeout_not_isolation_proof') {
      throw new K8sClientError(
        409,
        'seat_isolation_unproven',
        `refusing to activate destination because source ${sourceTargetKey} isolation is unproven (${proof?.reason || 'unproven'})`,
        { proof },
      )
    }
    // 4. Only now activate destination (guaranteeing at most 1 active holder).
    const activated = await activateDestination()
    return { ok: true, sourceTargetKey, proof, activated }
  }
}
