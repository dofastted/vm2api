/**
 * k8s_clusters, k8s_workloads, k8s_gemini_accounts, control_plane_leases, and
 * control_plane_inflight_ledger repository.
 *
 * Security invariant: secrets (gate_admin_token, gate_dispatch_token, workload
 * internal_token) are encrypted at rest via maybeEncrypt and NEVER returned by
 * list()/get(); only explicit *Secrets() accessors decrypt them for runtime use.
 */

import { getDb } from '../database.mjs'
import { maybeDecrypt, maybeEncrypt } from '../secure.mjs'

const CLUSTER_PUBLIC_COLUMNS = [
  'id',
  'label',
  'mode',
  'namespace',
  'service_domain',
  'gate_address',
  'gate_port',
  'gate_cert_sha256',
  'in_cluster_api_url',
  'in_cluster_sa_token_path',
  'in_cluster_ca_path',
  'node_selector_json',
  'status',
  'created_at',
  'updated_at',
]

const WORKLOAD_PUBLIC_COLUMNS = [
  'id',
  'cluster_id',
  'kind',
  'logical_id',
  'namespace',
  'workload_name',
  'service_name',
  'port',
  'desired_state',
  'seat_state',
  'seat_pause_reason',
  'active_pod_uid',
  'active_node_name',
  'endpoint_host',
  'license_valid',
  'machine_id_hash',
  'enabled',
  'config_json',
  'created_at',
  'updated_at',
]

const GEMINI_ACCOUNT_COLUMNS = [
  'id',
  'cluster_id',
  'shard_id',
  'account_id',
  'label',
  'proxy_id',
  'proxy_sha256',
  'seat_state',
  'seat_pause_reason',
  'license_valid',
  'enabled',
  'active_pod_uid',
  'models_json',
  'created_at',
  'updated_at',
]

function parseJsonSafe(raw, fallback) {
  if (typeof raw !== 'string' || !raw.trim()) return fallback
  try {
    const parsed = JSON.parse(raw)
    return parsed && typeof parsed === 'object' ? parsed : fallback
  } catch {
    return fallback
  }
}

function hydrateCluster(row) {
  if (!row) return null
  return {
    id: row.id,
    label: row.label,
    mode: row.mode,
    namespace: row.namespace,
    service_domain: row.service_domain,
    gate_address: row.gate_address || null,
    gate_port: row.gate_port ?? null,
    gate_cert_sha256: row.gate_cert_sha256 || null,
    in_cluster_api_url: row.in_cluster_api_url || null,
    in_cluster_sa_token_path: row.in_cluster_sa_token_path || null,
    in_cluster_ca_path: row.in_cluster_ca_path || null,
    node_selector: parseJsonSafe(row.node_selector_json, {}),
    status: row.status,
    created_at: row.created_at,
    updated_at: row.updated_at,
  }
}

function hydrateWorkload(row) {
  if (!row) return null
  return {
    id: row.id,
    cluster_id: row.cluster_id,
    kind: row.kind,
    logical_id: row.logical_id,
    namespace: row.namespace,
    workload_name: row.workload_name,
    service_name: row.service_name,
    port: row.port,
    desired_state: row.desired_state,
    seat_state: row.seat_state,
    seat_pause_reason: row.seat_pause_reason || null,
    active_pod_uid: row.active_pod_uid || null,
    active_node_name: row.active_node_name || null,
    endpoint_host: row.endpoint_host || null,
    license_valid: Boolean(row.license_valid),
    machine_id_hash: row.machine_id_hash || null,
    enabled: row.enabled !== 0 && row.enabled !== false,
    config: parseJsonSafe(row.config_json, {}),
    created_at: row.created_at,
    updated_at: row.updated_at,
  }
}

function hydrateGeminiAccount(row) {
  if (!row) return null
  const models = parseJsonSafe(row.models_json, [])
  return {
    id: row.id,
    cluster_id: row.cluster_id,
    shard_id: row.shard_id,
    account_id: row.account_id,
    label: row.label || '',
    proxy_id: row.proxy_id || null,
    proxy_sha256: row.proxy_sha256 || null,
    seat_state: row.seat_state,
    seat_pause_reason: row.seat_pause_reason || null,
    license_valid: Boolean(row.license_valid),
    enabled: row.enabled !== 0 && row.enabled !== false,
    active_pod_uid: row.active_pod_uid || null,
    models: Array.isArray(models) ? models : [],
    created_at: row.created_at,
    updated_at: row.updated_at,
  }
}

export class K8sClustersRepo {
  constructor(db = getDb()) {
    this.db = db
    this._stmts = new Map()
  }

  _stmt(sql) {
    let stmt = this._stmts.get(sql)
    if (!stmt) {
      stmt = this.db.prepare(sql)
      this._stmts.set(sql, stmt)
    }
    return stmt
  }

  // --- Clusters ---

  listClusters() {
    const sql = `SELECT ${CLUSTER_PUBLIC_COLUMNS.join(', ')} FROM k8s_clusters ORDER BY created_at ASC, id ASC`
    return this._stmt(sql).all().map(hydrateCluster)
  }

  getCluster(id) {
    const sql = `SELECT ${CLUSTER_PUBLIC_COLUMNS.join(', ')} FROM k8s_clusters WHERE id = ?`
    return hydrateCluster(this._stmt(sql).get(id))
  }

  getClusterSecrets(id) {
    const row = this._stmt('SELECT gate_admin_token, gate_dispatch_token FROM k8s_clusters WHERE id = ?').get(id)
    if (!row) return null
    return {
      gateAdminToken: maybeDecrypt(row.gate_admin_token),
      gateDispatchToken: maybeDecrypt(row.gate_dispatch_token),
    }
  }

  insertCluster(cluster, now = new Date().toISOString()) {
    this._stmt(`
      INSERT INTO k8s_clusters (
        id, label, mode, namespace, service_domain,
        gate_address, gate_port, gate_cert_sha256,
        gate_admin_token, gate_dispatch_token,
        in_cluster_api_url, in_cluster_sa_token_path, in_cluster_ca_path,
        node_selector_json, status, created_at, updated_at
      ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
    `).run(
      cluster.id,
      cluster.label,
      cluster.mode,
      cluster.namespace || 'vm2api',
      cluster.service_domain || 'cluster.local',
      cluster.gate_address ?? null,
      cluster.gate_port ?? null,
      cluster.gate_cert_sha256 ?? null,
      maybeEncrypt(cluster.gate_admin_token ?? null),
      maybeEncrypt(cluster.gate_dispatch_token ?? null),
      cluster.in_cluster_api_url ?? null,
      cluster.in_cluster_sa_token_path ?? null,
      cluster.in_cluster_ca_path ?? null,
      JSON.stringify(cluster.node_selector && typeof cluster.node_selector === 'object' ? cluster.node_selector : {}),
      cluster.status || 'active',
      now,
      now,
    )
    return this.getCluster(cluster.id)
  }

  updateCluster(id, patch, now = new Date().toISOString()) {
    const existing = this.getCluster(id)
    if (!existing) return null
    const secrets = this.getClusterSecrets(id) || {}
    const nextAdmin = patch.gate_admin_token !== undefined ? patch.gate_admin_token : (secrets.gateAdminToken ?? null)
    const nextDispatch =
      patch.gate_dispatch_token !== undefined ? patch.gate_dispatch_token : (secrets.gateDispatchToken ?? null)
    this._stmt(`
      UPDATE k8s_clusters
      SET label = ?, namespace = ?, service_domain = ?,
          gate_address = ?, gate_port = ?, gate_cert_sha256 = ?,
          gate_admin_token = ?, gate_dispatch_token = ?,
          in_cluster_api_url = ?, in_cluster_sa_token_path = ?, in_cluster_ca_path = ?,
          node_selector_json = ?, status = ?, updated_at = ?
      WHERE id = ?
    `).run(
      patch.label ?? existing.label,
      patch.namespace ?? existing.namespace,
      patch.service_domain ?? existing.service_domain,
      patch.gate_address !== undefined ? patch.gate_address : existing.gate_address,
      patch.gate_port !== undefined ? patch.gate_port : existing.gate_port,
      patch.gate_cert_sha256 !== undefined ? patch.gate_cert_sha256 : existing.gate_cert_sha256,
      maybeEncrypt(nextAdmin),
      maybeEncrypt(nextDispatch),
      patch.in_cluster_api_url !== undefined ? patch.in_cluster_api_url : existing.in_cluster_api_url,
      patch.in_cluster_sa_token_path !== undefined ? patch.in_cluster_sa_token_path : existing.in_cluster_sa_token_path,
      patch.in_cluster_ca_path !== undefined ? patch.in_cluster_ca_path : existing.in_cluster_ca_path,
      JSON.stringify(patch.node_selector !== undefined ? patch.node_selector : existing.node_selector),
      patch.status ?? existing.status,
      now,
      id,
    )
    return this.getCluster(id)
  }

  setClusterStatus(id, status, now = new Date().toISOString()) {
    const changed = this._stmt('UPDATE k8s_clusters SET status = ?, updated_at = ? WHERE id = ?').run(
      status,
      now,
      id,
    ).changes
    return changed > 0 ? this.getCluster(id) : null
  }

  removeCluster(id) {
    return this._stmt('DELETE FROM k8s_clusters WHERE id = ?').run(id).changes > 0
  }

  // --- Workloads (CRAG slots & Gemini shards) ---

  listWorkloads({ clusterId = null, kind = null } = {}) {
    const clauses = []
    const params = []
    if (clusterId) {
      clauses.push('cluster_id = ?')
      params.push(clusterId)
    }
    if (kind) {
      clauses.push('kind = ?')
      params.push(kind)
    }
    const where = clauses.length ? `WHERE ${clauses.join(' AND ')}` : ''
    const sql = `SELECT ${WORKLOAD_PUBLIC_COLUMNS.join(', ')} FROM k8s_workloads ${where} ORDER BY created_at ASC, id ASC`
    return this._stmt(sql)
      .all(...params)
      .map(hydrateWorkload)
  }

  getWorkload(id) {
    const sql = `SELECT ${WORKLOAD_PUBLIC_COLUMNS.join(', ')} FROM k8s_workloads WHERE id = ?`
    return hydrateWorkload(this._stmt(sql).get(id))
  }

  getWorkloadByKey(clusterId, kind, logicalId) {
    const sql = `SELECT ${WORKLOAD_PUBLIC_COLUMNS.join(', ')} FROM k8s_workloads WHERE cluster_id = ? AND kind = ? AND logical_id = ?`
    return hydrateWorkload(this._stmt(sql).get(clusterId, kind, logicalId))
  }

  getWorkloadSecrets(id) {
    const row = this._stmt('SELECT internal_token FROM k8s_workloads WHERE id = ?').get(id)
    if (!row) return null
    return {
      internalToken: maybeDecrypt(row.internal_token),
    }
  }

  upsertWorkload(workload, now = new Date().toISOString()) {
    const existing = this.getWorkload(workload.id)
    const existingSecrets = existing ? this.getWorkloadSecrets(workload.id) : null
    const token = workload.internal_token ?? existingSecrets?.internalToken
    if (!token) throw new Error('workload internal_token is required')
    this._stmt(`
      INSERT INTO k8s_workloads (
        id, cluster_id, kind, logical_id, namespace, workload_name, service_name, port,
        internal_token, desired_state, seat_state, seat_pause_reason,
        active_pod_uid, active_node_name, endpoint_host,
        license_valid, machine_id_hash, enabled, config_json, created_at, updated_at
      ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
      ON CONFLICT(id) DO UPDATE SET
        namespace = excluded.namespace,
        workload_name = excluded.workload_name,
        service_name = excluded.service_name,
        port = excluded.port,
        internal_token = excluded.internal_token,
        desired_state = excluded.desired_state,
        seat_state = excluded.seat_state,
        seat_pause_reason = excluded.seat_pause_reason,
        active_pod_uid = excluded.active_pod_uid,
        active_node_name = excluded.active_node_name,
        endpoint_host = excluded.endpoint_host,
        license_valid = excluded.license_valid,
        machine_id_hash = excluded.machine_id_hash,
        enabled = excluded.enabled,
        config_json = excluded.config_json,
        updated_at = excluded.updated_at
    `).run(
      workload.id,
      workload.cluster_id,
      workload.kind,
      workload.logical_id,
      workload.namespace,
      workload.workload_name,
      workload.service_name,
      workload.port,
      maybeEncrypt(token),
      workload.desired_state ?? existing?.desired_state ?? 'running',
      workload.seat_state ?? existing?.seat_state ?? 'active',
      workload.seat_pause_reason !== undefined ? workload.seat_pause_reason : (existing?.seat_pause_reason ?? null),
      workload.active_pod_uid !== undefined ? workload.active_pod_uid : (existing?.active_pod_uid ?? null),
      workload.active_node_name !== undefined ? workload.active_node_name : (existing?.active_node_name ?? null),
      workload.endpoint_host !== undefined ? workload.endpoint_host : (existing?.endpoint_host ?? null),
      workload.license_valid !== undefined ? (workload.license_valid ? 1 : 0) : existing?.license_valid ? 1 : 0,
      workload.machine_id_hash !== undefined ? workload.machine_id_hash : (existing?.machine_id_hash ?? null),
      workload.enabled !== undefined ? (workload.enabled ? 1 : 0) : existing ? (existing.enabled ? 1 : 0) : 1,
      JSON.stringify(workload.config !== undefined ? workload.config : existing?.config || {}),
      existing?.created_at || now,
      now,
    )
    return this.getWorkload(workload.id)
  }

  updateWorkloadSeat(
    id,
    { seat_state, seat_pause_reason = null, active_pod_uid, active_node_name, license_valid, endpoint_host },
    now = new Date().toISOString(),
  ) {
    const existing = this.getWorkload(id)
    if (!existing) return null
    this._stmt(`
      UPDATE k8s_workloads
      SET seat_state = ?, seat_pause_reason = ?, active_pod_uid = ?, active_node_name = ?,
          license_valid = ?, endpoint_host = ?, updated_at = ?
      WHERE id = ?
    `).run(
      seat_state ?? existing.seat_state,
      seat_pause_reason,
      active_pod_uid !== undefined ? active_pod_uid : existing.active_pod_uid,
      active_node_name !== undefined ? active_node_name : existing.active_node_name,
      license_valid !== undefined ? (license_valid ? 1 : 0) : existing.license_valid ? 1 : 0,
      endpoint_host !== undefined ? endpoint_host : existing.endpoint_host,
      now,
      id,
    )
    return this.getWorkload(id)
  }

  setWorkloadEnabled(id, enabled, now = new Date().toISOString()) {
    const seatState = enabled ? 'active' : 'manual_paused'
    const reason = enabled ? null : 'admin_disabled'
    const changed = this._stmt(
      'UPDATE k8s_workloads SET enabled = ?, seat_state = ?, seat_pause_reason = ?, updated_at = ? WHERE id = ?',
    ).run(enabled ? 1 : 0, seatState, reason, now, id).changes
    return changed > 0 ? this.getWorkload(id) : null
  }

  removeWorkload(id) {
    return this._stmt('DELETE FROM k8s_workloads WHERE id = ?').run(id).changes > 0
  }

  // --- K8S Gemini Shard Accounts ---

  listGeminiAccounts({ clusterId = null, shardId = null } = {}) {
    const clauses = []
    const params = []
    if (clusterId) {
      clauses.push('cluster_id = ?')
      params.push(clusterId)
    }
    if (shardId) {
      clauses.push('shard_id = ?')
      params.push(shardId)
    }
    const where = clauses.length ? `WHERE ${clauses.join(' AND ')}` : ''
    const sql = `SELECT ${GEMINI_ACCOUNT_COLUMNS.join(', ')} FROM k8s_gemini_accounts ${where} ORDER BY created_at ASC, id ASC`
    return this._stmt(sql)
      .all(...params)
      .map(hydrateGeminiAccount)
  }

  getGeminiAccount(id) {
    const sql = `SELECT ${GEMINI_ACCOUNT_COLUMNS.join(', ')} FROM k8s_gemini_accounts WHERE id = ?`
    return hydrateGeminiAccount(this._stmt(sql).get(id))
  }

  upsertGeminiAccount(account, now = new Date().toISOString()) {
    const existing = this.getGeminiAccount(account.id)
    this._stmt(`
      INSERT INTO k8s_gemini_accounts (
        id, cluster_id, shard_id, account_id, label, proxy_id, proxy_sha256,
        seat_state, seat_pause_reason, license_valid, enabled, active_pod_uid,
        models_json, created_at, updated_at
      ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
      ON CONFLICT(id) DO UPDATE SET
        label = excluded.label,
        proxy_id = excluded.proxy_id,
        proxy_sha256 = excluded.proxy_sha256,
        seat_state = excluded.seat_state,
        seat_pause_reason = excluded.seat_pause_reason,
        license_valid = excluded.license_valid,
        enabled = excluded.enabled,
        active_pod_uid = excluded.active_pod_uid,
        models_json = excluded.models_json,
        updated_at = excluded.updated_at
    `).run(
      account.id,
      account.cluster_id,
      account.shard_id,
      account.account_id,
      account.label ?? existing?.label ?? '',
      account.proxy_id !== undefined ? account.proxy_id : (existing?.proxy_id ?? null),
      account.proxy_sha256 !== undefined ? account.proxy_sha256 : (existing?.proxy_sha256 ?? null),
      account.seat_state ?? existing?.seat_state ?? 'active',
      account.seat_pause_reason !== undefined ? account.seat_pause_reason : (existing?.seat_pause_reason ?? null),
      account.license_valid !== undefined
        ? account.license_valid
          ? 1
          : 0
        : existing
          ? existing.license_valid
            ? 1
            : 0
          : 1,
      account.enabled !== undefined ? (account.enabled ? 1 : 0) : existing ? (existing.enabled ? 1 : 0) : 1,
      account.active_pod_uid !== undefined ? account.active_pod_uid : (existing?.active_pod_uid ?? null),
      JSON.stringify(Array.isArray(account.models) ? account.models : existing?.models || []),
      existing?.created_at || now,
      now,
    )
    return this.getGeminiAccount(account.id)
  }

  updateGeminiAccountSeat(
    id,
    { seat_state, seat_pause_reason = null, active_pod_uid, license_valid },
    now = new Date().toISOString(),
  ) {
    const existing = this.getGeminiAccount(id)
    if (!existing) return null
    this._stmt(`
      UPDATE k8s_gemini_accounts
      SET seat_state = ?, seat_pause_reason = ?, active_pod_uid = ?, license_valid = ?, updated_at = ?
      WHERE id = ?
    `).run(
      seat_state ?? existing.seat_state,
      seat_pause_reason,
      active_pod_uid !== undefined ? active_pod_uid : existing.active_pod_uid,
      license_valid !== undefined ? (license_valid ? 1 : 0) : existing.license_valid ? 1 : 0,
      now,
      id,
    )
    return this.getGeminiAccount(id)
  }

  setGeminiAccountEnabled(id, enabled, now = new Date().toISOString()) {
    const existing = this.getGeminiAccount(id)
    if (!existing) return null
    const nextSeatState = enabled
      ? existing.seat_state === 'manual_paused'
        ? 'active'
        : existing.seat_state
      : 'manual_paused'
    const nextReason = enabled
      ? existing.seat_state === 'manual_paused'
        ? null
        : existing.seat_pause_reason
      : 'admin_disabled'
    this._stmt(
      'UPDATE k8s_gemini_accounts SET enabled = ?, seat_state = ?, seat_pause_reason = ?, updated_at = ? WHERE id = ?',
    ).run(enabled ? 1 : 0, nextSeatState, nextReason, now, id)
    return this.getGeminiAccount(id)
  }

  removeGeminiAccount(id) {
    return this._stmt('DELETE FROM k8s_gemini_accounts WHERE id = ?').run(id).changes > 0
  }

  // --- D5 Control-Plane Single-Active Lease & In-Flight Occupancy Ledger ---

  verifyControlPlaneState() {
    // Bindings and administrative flags are read from the database on demand, not a boot cache.
    this._stmt('SELECT id, status FROM k8s_clusters LIMIT 1').get()
    this._stmt('SELECT id, enabled, seat_state FROM k8s_workloads LIMIT 1').get()
    this._stmt('SELECT id, enabled, seat_state FROM k8s_gemini_accounts LIMIT 1').get()
  }

  getControlPlaneLease(leaseName = 'vm2api-control-plane') {
    const row = this._stmt('SELECT * FROM control_plane_leases WHERE lease_name = ?').get(leaseName)
    return row ? { ...row } : null
  }

  insertControlPlaneLease(lease) {
    const res = this._stmt(`
      INSERT INTO control_plane_leases (
        lease_name, holder_id, fencing_epoch, acquired_at, renewed_at,
        expires_at, isolated_previous_holder, reconciled_at
      ) VALUES (?, ?, ?, ?, ?, ?, ?, ?)
      ON CONFLICT(lease_name) DO NOTHING
    `).run(
      lease.lease_name,
      lease.holder_id,
      lease.fencing_epoch,
      lease.acquired_at,
      lease.renewed_at,
      lease.expires_at,
      lease.isolated_previous_holder ?? null,
      lease.reconciled_at ?? null,
    )
    return res.changes > 0
  }

  compareAndSwapControlPlaneLease({
    leaseName = 'vm2api-control-plane',
    expectedEpoch,
    holderId,
    nextEpoch,
    acquiredAt,
    renewedAt,
    expiresAt,
    isolatedPreviousHolder = null,
    reconciledAt = null,
  }) {
    const res = this._stmt(`
      UPDATE control_plane_leases
      SET holder_id = ?, fencing_epoch = ?, acquired_at = ?, renewed_at = ?,
          expires_at = ?, isolated_previous_holder = ?, reconciled_at = ?
      WHERE lease_name = ? AND fencing_epoch = ?
    `).run(
      holderId,
      nextEpoch,
      acquiredAt,
      renewedAt,
      expiresAt,
      isolatedPreviousHolder,
      reconciledAt,
      leaseName,
      expectedEpoch,
    )
    return res.changes > 0
  }

  renewControlPlaneLease({ leaseName = 'vm2api-control-plane', holderId, fencingEpoch, renewedAt, expiresAt }) {
    const res = this._stmt(`
      UPDATE control_plane_leases
      SET renewed_at = ?, expires_at = ?
      WHERE lease_name = ? AND holder_id = ? AND fencing_epoch = ? AND expires_at > ?
    `).run(renewedAt, expiresAt, leaseName, holderId, fencingEpoch, renewedAt)
    return res.changes > 0
  }

  markControlPlaneLeaseReconciled({ leaseName = 'vm2api-control-plane', holderId, fencingEpoch, reconciledAt }) {
    const res = this._stmt(`
      UPDATE control_plane_leases
      SET reconciled_at = ?
      WHERE lease_name = ? AND holder_id = ? AND fencing_epoch = ?
    `).run(reconciledAt, leaseName, holderId, fencingEpoch)
    return res.changes > 0
  }

  releaseControlPlaneLease({ leaseName, holderId, fencingEpoch, releasedAt }) {
    const res = this._stmt(`
      UPDATE control_plane_leases
      SET isolated_previous_holder = 'clean_release', expires_at = ?
      WHERE lease_name = ? AND holder_id = ? AND fencing_epoch = ? AND expires_at > ?
        AND NOT EXISTS (
          SELECT 1 FROM control_plane_inflight_ledger
          WHERE holder_id = ? AND state IN ('accepted', 'committed')
        )
    `).run(releasedAt, leaseName, holderId, fencingEpoch, releasedAt, holderId)
    return res.changes > 0
  }

  recordInflightTurn({ requestId, holderId, fencingEpoch, leaseName, targetType, targetKey }, now) {
    return (
      this._stmt(`
      INSERT INTO control_plane_inflight_ledger (
        request_id, holder_id, fencing_epoch, target_type, target_key, state, metered, created_at, updated_at
      )
      SELECT ?, holder_id, fencing_epoch, ?, ?, 'accepted', 0, ?, ? FROM control_plane_leases
      WHERE lease_name = ? AND holder_id = ? AND fencing_epoch = ? AND expires_at > ? AND reconciled_at IS NOT NULL
      ON CONFLICT(request_id) DO NOTHING
    `).run(requestId, targetType, targetKey, now, now, leaseName, holderId, fencingEpoch, now).changes > 0
    )
  }

  getInflightTurn(requestId) {
    const row = this._stmt('SELECT * FROM control_plane_inflight_ledger WHERE request_id = ?').get(requestId)
    return row ? { ...row, metered: Boolean(row.metered) } : null
  }

  listOpenInflightTurns() {
    return this._stmt(
      "SELECT * FROM control_plane_inflight_ledger WHERE state IN ('accepted', 'committed', 'reconciled') ORDER BY created_at ASC",
    )
      .all()
      .map((row) => ({ ...row, metered: Boolean(row.metered) }))
  }

  commitInflightTurn({ requestId, leaseName, holderId, fencingEpoch }, now) {
    return (
      this._stmt(`
      UPDATE control_plane_inflight_ledger SET state = 'committed', updated_at = ?
      WHERE request_id = ? AND holder_id = ? AND fencing_epoch = ? AND state = 'accepted'
        AND EXISTS (SELECT 1 FROM control_plane_leases
          WHERE lease_name = ? AND holder_id = ? AND fencing_epoch = ? AND expires_at > ?)
    `).run(now, requestId, holderId, fencingEpoch, leaseName, holderId, fencingEpoch, now).changes > 0
    )
  }

  settleInflightTurn({ requestId, leaseName, holderId, fencingEpoch, aborted, uncertain = false }, now) {
    return (
      this._stmt(`
      UPDATE control_plane_inflight_ledger SET state = ?, metered = ?, updated_at = ?
      WHERE request_id = ? AND metered = 0 AND (
        (holder_id = ? AND fencing_epoch = ? AND state IN ('accepted', 'committed')) OR (? = 0 AND state = 'reconciled')
      ) AND EXISTS (SELECT 1 FROM control_plane_leases
        WHERE lease_name = ? AND holder_id = ? AND fencing_epoch = ? AND expires_at > ?)
    `).run(
        uncertain ? 'reconciled' : aborted ? 'aborted' : 'completed',
        uncertain || aborted ? 0 : 1,
        now,
        requestId,
        holderId,
        fencingEpoch,
        uncertain ? 1 : 0,
        leaseName,
        holderId,
        fencingEpoch,
        now,
      ).changes > 0
    )
  }

  reconcileStaleInflightTurns(holderId, now) {
    this._stmt(`
      UPDATE control_plane_inflight_ledger
      SET state = 'reconciled', updated_at = ?
      WHERE holder_id <> ? AND state IN ('accepted', 'committed')
    `).run(now, holderId)
  }

  reconciledOccupancy(targetKey) {
    const row = this._stmt(`
      SELECT COUNT(*) AS count FROM control_plane_inflight_ledger WHERE state = 'reconciled' AND target_key = ?
    `).get(targetKey)
    return Number(row.count)
  }

  reconciledTargets() {
    return Object.fromEntries(
      this._stmt(`
      SELECT target_key, COUNT(*) AS count FROM control_plane_inflight_ledger WHERE state = 'reconciled' GROUP BY target_key
    `)
        .all()
        .map((row) => [row.target_key, Number(row.count)]),
    )
  }
}
