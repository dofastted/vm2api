/**
 * Kubernetes cluster transport clients:
 * - ExternalGateK8sClient: dials `kin-k8s-gate` over TLS 1.3 with strict leaf
 *   certificate SHA-256 pinning verified BEFORE any HTTP request bytes or
 *   tokens are written. Strictly separates `gateAdminToken` (/v1/k8s/*) from
 *   `gateDispatchToken` + `internalToken` (/v1/dispatch/*).
 * - InClusterK8sClient: talks directly to the local K8S API Server via a
 *   namespace-scoped ServiceAccount token + CA bundle, and opens direct per-
 *   request TCP HTTP/SSE connections to Headless Service Pod DNS / Pod IP.
 */

import crypto from 'node:crypto'
import fs from 'node:fs'
import http from 'node:http'
import https from 'node:https'
import tls from 'node:tls'
import {
  assertLogicalId,
  assertNamespace,
  cragWorkloadName,
  geminiWorkloadName,
  headlessPodDns,
} from './k8s-target.mjs'
import { evaluateNodeBaseline, REQUIRED_NODE_BASELINE_LABELS } from './k8s-seat-fencing.mjs'

export const K8S_DIAL_TIMEOUT_MS = 5_000
export const K8S_CONTROL_TIMEOUT_MS = 15_000
const MAX_JSON_RESPONSE_BYTES = 4 * 1024 * 1024
const CERT_SHA256_RE = /^[0-9a-f]{64}$/

export class K8sClientError extends Error {
  constructor(status, code, message, extra = {}) {
    super(message)
    this.name = 'K8sClientError'
    this.status = status
    this.code = code
    Object.assign(this, extra)
  }
}

export function normalizeCertSha256(pin) {
  const clean = String(pin || '')
    .trim()
    .replaceAll(':', '')
    .toLowerCase()
  if (!CERT_SHA256_RE.test(clean)) return ''
  return clean
}

/**
 * Connect a TLS 1.3 socket and verify leaf certificate SHA-256 BEFORE returning
 * the socket. On mismatch, destroys the socket immediately with zero HTTP bytes sent.
 */
export function connectPinnedTls({ host, port, certSha256, timeoutMs = K8S_DIAL_TIMEOUT_MS, signal = null }) {
  const expectedPin = normalizeCertSha256(certSha256)
  return new Promise((resolve, reject) => {
    if (!expectedPin) {
      reject(new K8sClientError(400, 'gate_cert_pin_missing', 'pinned gate certificate SHA-256 is required'))
      return
    }
    if (signal?.aborted) {
      reject(new K8sClientError(499, 'ABORT_ERR', 'aborted before TLS connect'))
      return
    }
    const sock = tls.connect({
      host,
      port: Number(port),
      rejectUnauthorized: false,
      minVersion: 'TLSv1.3',
      noDelay: true,
      keepAlive: true,
      keepAliveInitialDelay: 30_000,
    })
    let settled = false
    const onAbort = () => {
      fail(new K8sClientError(499, 'ABORT_ERR', 'aborted during TLS handshake'))
    }
    const cleanup = () => {
      clearTimeout(timer)
      if (signal) signal.removeEventListener('abort', onAbort)
    }
    const fail = (err) => {
      if (settled) return
      settled = true
      cleanup()
      sock.destroy()
      reject(err)
    }
    const timer = setTimeout(() => {
      fail(new K8sClientError(504, 'gate_unreachable', `gate TLS handshake timed out after ${timeoutMs}ms`))
    }, timeoutMs)
    timer.unref?.()
    if (signal) signal.addEventListener('abort', onAbort, { once: true })

    sock.once('secureConnect', () => {
      if (settled) return
      const peer = sock.getPeerCertificate()
      const presented = normalizeCertSha256(peer?.fingerprint256 || '')
      if (!presented || presented !== expectedPin) {
        fail(
          new K8sClientError(502, 'gate_cert_mismatch', 'gate TLS certificate fingerprint does not match pin', {
            expectedPin,
            presentedPin: presented || null,
          }),
        )
        return
      }
      settled = true
      cleanup()
      resolve(sock)
    })
    sock.once('error', (err) => {
      fail(new K8sClientError(502, 'gate_unreachable', err?.message || 'gate connection failed'))
    })
    sock.once('close', () => {
      fail(new K8sClientError(502, 'gate_unreachable', 'gate closed connection before TLS handshake completed'))
    })
  })
}

/**
 * Probe an external `kin-k8s-gate` endpoint solely to inspect its TLS 1.3 leaf
 * certificate SHA-256 fingerprint for operator pinning (no tokens are sent!).
 */
export function probeK8sGateCert({ host, port, timeoutMs = K8S_DIAL_TIMEOUT_MS }) {
  return new Promise((resolve, reject) => {
    const sock = tls.connect({
      host,
      port: Number(port),
      rejectUnauthorized: false,
      minVersion: 'TLSv1.3',
      noDelay: true,
    })
    let settled = false
    const finish = (err, data) => {
      if (settled) return
      settled = true
      clearTimeout(timer)
      sock.destroy()
      if (err) reject(err)
      else resolve(data)
    }
    const timer = setTimeout(() => {
      finish(new K8sClientError(504, 'gate_unreachable', `gate probe timed out after ${timeoutMs}ms`))
    }, timeoutMs)
    timer.unref?.()
    sock.once('secureConnect', () => {
      const peer = sock.getPeerCertificate()
      const certSha256 = normalizeCertSha256(peer?.fingerprint256 || '')
      if (!certSha256) {
        finish(new K8sClientError(502, 'gate_cert_missing', 'gate presented no peer certificate'))
        return
      }
      finish(null, {
        cert_sha256: certSha256,
        subject: peer?.subject?.CN || null,
        valid_from: peer?.valid_from || null,
        valid_to: peer?.valid_to || null,
        protocol: sock.getProtocol?.() || 'TLSv1.3',
      })
    })
    sock.once('error', (err) => finish(new K8sClientError(502, 'gate_unreachable', err?.message || 'probe failed')))
  })
}

class SingleSocketAgent extends http.Agent {
  constructor(socket) {
    super({ keepAlive: false, maxSockets: 1 })
    this._socket = socket
    this._used = false
  }

  createConnection() {
    if (this._used) {
      throw new K8sClientError(500, 'gate_socket_reused', 'pinned TLS socket may only be used once')
    }
    this._used = true
    return this._socket
  }
}

/**
 * Perform one HTTP/1.1 request over a freshly opened, leaf-cert-pinned TLS 1.3
 * connection. Resolves with the raw `http.IncomingMessage` so callers can read
 * JSON or stream SSE chunks immediately.
 */
export async function pinnedHttpsRequest({
  host,
  port,
  certSha256,
  method = 'GET',
  path,
  headers = {},
  body = null,
  timeoutMs = K8S_CONTROL_TIMEOUT_MS,
  timeoutMode = 'overall',
  signal = null,
  onRequestStarted = null,
  beforeSend = null,
}) {
  const sock = await connectPinnedTls({
    host,
    port,
    certSha256,
    timeoutMs: Math.min(timeoutMs || K8S_DIAL_TIMEOUT_MS, K8S_DIAL_TIMEOUT_MS),
    signal,
  })
  try {
    beforeSend?.()
  } catch (err) {
    sock.destroy()
    throw err
  }
  const payload =
    body == null
      ? null
      : Buffer.isBuffer(body)
        ? body
        : Buffer.from(typeof body === 'string' ? body : JSON.stringify(body), 'utf8')
  const reqHeaders = {
    Host: `${host}:${port}`,
    Connection: 'close',
    ...headers,
  }
  if (payload != null) {
    const hasCt = Object.keys(reqHeaders).some((k) => k.toLowerCase() === 'content-type')
    if (!hasCt) reqHeaders['content-type'] = 'application/json'
    reqHeaders['content-length'] = String(payload.length)
  }

  return new Promise((resolve, reject) => {
    const agent = new SingleSocketAgent(sock)
    let timer = null
    let settled = false
    const clearTimer = () => {
      if (timer) {
        clearTimeout(timer)
        timer = null
      }
    }
    const onAbort = () => {
      if (req && !req.destroyed) req.destroy(new K8sClientError(499, 'ABORT_ERR', 'request aborted'))
    }
    const cleanup = () => {
      clearTimer()
      if (signal) signal.removeEventListener('abort', onAbort)
    }

    const req = http.request(
      {
        agent,
        method,
        path,
        headers: reqHeaders,
      },
      (res) => {
        if (timeoutMode === 'first-byte') clearTimer()
        if (settled) return
        settled = true
        res.once('close', cleanup)
        if (timeoutMode !== 'first-byte') {
          res.once('end', clearTimer)
          res.once('close', clearTimer)
        }
        resolve(res)
      },
    )
    if (timeoutMs > 0) {
      timer = setTimeout(() => {
        req.destroy(new K8sClientError(504, 'gate_timeout', `gate request timed out after ${timeoutMs}ms`))
      }, timeoutMs)
      timer.unref?.()
    }
    req.once('error', (err) => {
      if (settled) return
      settled = true
      cleanup()
      reject(
        err instanceof K8sClientError ? err : new K8sClientError(502, 'gate_unreachable', err?.message || 'gate error'),
      )
    })
    if (signal) {
      if (signal.aborted) {
        onAbort()
        return
      }
      signal.addEventListener('abort', onAbort, { once: true })
    }
    if (payload) req.write(payload)
    req.end()
    onRequestStarted?.()
  })
}

async function readJsonResponse(res) {
  const chunks = []
  let total = 0
  for await (const chunk of res) {
    if (total < MAX_JSON_RESPONSE_BYTES) {
      chunks.push(chunk.subarray(0, MAX_JSON_RESPONSE_BYTES - total))
      total += chunk.length
    }
  }
  const raw = Buffer.concat(chunks).toString('utf8')
  let parsed = null
  try {
    parsed = raw ? JSON.parse(raw) : {}
  } catch {
    parsed = { raw }
  }
  return { status: res.statusCode || 500, headers: res.headers, body: parsed, raw }
}

/**
 * External K8S cluster client communicating strictly through a pinned-TLS
 * `kin-k8s-gate` instance.
 */
export class ExternalGateK8sClient {
  constructor({
    clusterId,
    namespace,
    gateAddress,
    gatePort = 7791,
    gateCertSha256,
    gateAdminToken,
    gateDispatchToken,
  }) {
    this.mode = 'external_gate'
    this.clusterId = clusterId
    this.namespace = assertNamespace(namespace || 'vm2api')
    this.gateAddress = gateAddress
    this.gatePort = Number(gatePort || 7791)
    this.gateCertSha256 = normalizeCertSha256(gateCertSha256)
    this.gateAdminToken = gateAdminToken || ''
    this.gateDispatchToken = gateDispatchToken || ''
  }

  async _adminJson(method, path, body = null, { timeoutMs = K8S_CONTROL_TIMEOUT_MS, signal = null } = {}) {
    if (!this.gateAdminToken) {
      throw new K8sClientError(401, 'gate_admin_token_missing', 'external cluster admin token is not configured')
    }
    const res = await pinnedHttpsRequest({
      host: this.gateAddress,
      port: this.gatePort,
      certSha256: this.gateCertSha256,
      method,
      path,
      headers: {
        'X-Kin-Gate-Admin-Token': this.gateAdminToken,
      },
      body,
      timeoutMs,
      signal,
    })
    const out = await readJsonResponse(res)
    if (out.status < 200 || out.status >= 300 || out.body?.ok === false) {
      const errObj = out.body?.error || {}
      throw new K8sClientError(
        out.status >= 400 ? out.status : 502,
        errObj.code || 'gate_control_error',
        errObj.message || `gate control call failed (${out.status})`,
        { responseBody: out.body },
      )
    }
    return out.body?.data ?? out.body
  }

  health(opts) {
    return this._adminJson('GET', '/v1/k8s/health', null, opts)
  }

  preflightNodes(opts) {
    return this._adminJson('GET', '/v1/k8s/nodes/preflight', null, opts)
  }

  listWorkloads(namespace = this.namespace, opts) {
    const ns = assertNamespace(namespace)
    return this._adminJson('GET', `/v1/k8s/namespaces/${ns}/workloads`, null, opts)
  }

  reconcileCragSlot(slotId, spec = {}, { namespace = this.namespace, ...opts } = {}) {
    const ns = assertNamespace(namespace)
    const id = assertLogicalId(slotId, 'slot_id')
    return this._adminJson('POST', `/v1/k8s/namespaces/${ns}/crag-slots/${id}/reconcile`, spec, opts)
  }

  statusCragSlot(slotId, { namespace = this.namespace, ...opts } = {}) {
    const ns = assertNamespace(namespace)
    const id = assertLogicalId(slotId, 'slot_id')
    return this._adminJson('GET', `/v1/k8s/namespaces/${ns}/crag-slots/${id}/status`, null, opts)
  }

  drainCragSlot(slotId, { namespace = this.namespace, ...opts } = {}) {
    const ns = assertNamespace(namespace)
    const id = assertLogicalId(slotId, 'slot_id')
    return this._adminJson('POST', `/v1/k8s/namespaces/${ns}/crag-slots/${id}/drain`, {}, opts)
  }

  deleteCragSlot(slotId, { namespace = this.namespace, ...opts } = {}) {
    const ns = assertNamespace(namespace)
    const id = assertLogicalId(slotId, 'slot_id')
    return this._adminJson('DELETE', `/v1/k8s/namespaces/${ns}/crag-slots/${id}`, null, opts)
  }

  reconcileGeminiShard(shardId, spec = {}, { namespace = this.namespace, ...opts } = {}) {
    const ns = assertNamespace(namespace)
    const id = assertLogicalId(shardId, 'shard_id')
    return this._adminJson('POST', `/v1/k8s/namespaces/${ns}/gemini-shards/${id}/reconcile`, spec, opts)
  }

  statusGeminiShard(shardId, { namespace = this.namespace, ...opts } = {}) {
    const ns = assertNamespace(namespace)
    const id = assertLogicalId(shardId, 'shard_id')
    return this._adminJson('GET', `/v1/k8s/namespaces/${ns}/gemini-shards/${id}/status`, null, opts)
  }

  drainGeminiShard(shardId, { namespace = this.namespace, ...opts } = {}) {
    const ns = assertNamespace(namespace)
    const id = assertLogicalId(shardId, 'shard_id')
    return this._adminJson('POST', `/v1/k8s/namespaces/${ns}/gemini-shards/${id}/drain`, {}, opts)
  }

  deleteGeminiShard(shardId, { namespace = this.namespace, ...opts } = {}) {
    const ns = assertNamespace(namespace)
    const id = assertLogicalId(shardId, 'shard_id')
    return this._adminJson('DELETE', `/v1/k8s/namespaces/${ns}/gemini-shards/${id}`, null, opts)
  }

  syncSecret(kind, targetId, payload, { namespace = this.namespace, ...opts } = {}) {
    const ns = assertNamespace(namespace)
    const id = assertLogicalId(targetId, 'target_id')
    return this._adminJson('PUT', `/v1/k8s/namespaces/${ns}/secrets/${kind}/${id}`, payload, opts)
  }

  getSecretMeta(kind, targetId, { namespace = this.namespace, ...opts } = {}) {
    const ns = assertNamespace(namespace)
    const id = assertLogicalId(targetId, 'target_id')
    return this._adminJson('GET', `/v1/k8s/namespaces/${ns}/secrets/${kind}/${id}`, null, opts)
  }

  deleteSecret(kind, targetId, { namespace = this.namespace, ...opts } = {}) {
    const ns = assertNamespace(namespace)
    const id = assertLogicalId(targetId, 'target_id')
    return this._adminJson('DELETE', `/v1/k8s/namespaces/${ns}/secrets/${kind}/${id}`, null, opts)
  }

  checkIsolationProof(
    kind,
    targetId,
    { previousPodUid = '', previousNodeName = '', namespace = this.namespace, ...opts } = {},
  ) {
    const ns = assertNamespace(namespace)
    const id = assertLogicalId(targetId, 'target_id')
    const params = new URLSearchParams()
    if (previousPodUid) params.set('previous_pod_uid', String(previousPodUid))
    if (previousNodeName) params.set('previous_node_name', String(previousNodeName))
    const qs = params.toString() ? `?${params.toString()}` : ''
    return this._adminJson('GET', `/v1/k8s/namespaces/${ns}/isolation/${kind}/${id}${qs}`, null, opts)
  }

  /**
   * Open one fresh pinned-TLS streaming connection to a CRAG slot or Gemini
   * shard through the Gate data-plane route. NEVER sends `gateAdminToken`.
   */
  dispatchStream({
    kind, // 'crag' | 'gemini'
    targetId,
    namespace = this.namespace,
    subpath,
    method = 'POST',
    headers = {},
    body = null,
    internalToken = '',
    timeoutMs = 180_000,
    timeoutMode = 'first-byte',
    signal = null,
    onRequestStarted = null,
    beforeSend = null,
  }) {
    if (!this.gateDispatchToken) {
      return Promise.reject(
        new K8sClientError(401, 'gate_dispatch_token_missing', 'external cluster dispatch token is not configured'),
      )
    }
    const ns = assertNamespace(namespace)
    const id = assertLogicalId(targetId, 'target_id')
    const cleanSub = String(subpath || '').startsWith('/') ? String(subpath) : `/${String(subpath || '')}`
    const cleanHeaders = {}
    for (const [k, v] of Object.entries(headers || {})) {
      const lower = k.toLowerCase()
      if (lower.startsWith('x-kin-gate-') || lower === 'authorization') continue
      cleanHeaders[k] = v
    }
    cleanHeaders['X-Kin-Gate-Dispatch-Token'] = this.gateDispatchToken
    if (internalToken) {
      cleanHeaders['X-Kin-Internal-Token'] = internalToken
      if (kind === 'crag') cleanHeaders['X-Internal-Token'] = internalToken
    }
    return pinnedHttpsRequest({
      host: this.gateAddress,
      port: this.gatePort,
      certSha256: this.gateCertSha256,
      method,
      path: `/v1/dispatch/${kind}/${ns}/${id}${cleanSub}`,
      headers: cleanHeaders,
      body,
      timeoutMs,
      timeoutMode,
      signal,
      onRequestStarted,
      beforeSend,
    })
  }
}

/**
 * In-Cluster K8S client using a namespace-scoped ServiceAccount token + CA for
 * orchestration and direct per-request TCP connections to Headless Service pod
 * DNS / verified Pod IP (never random load-balanced ClusterIP).
 */
export class InClusterK8sClient {
  constructor({
    clusterId,
    namespace,
    serviceDomain = 'cluster.local',
    apiUrl = null,
    saTokenPath = '/var/run/secrets/kubernetes.io/serviceaccount/token',
    caPath = '/var/run/secrets/kubernetes.io/serviceaccount/ca.crt',
    requiredNodeLabels = REQUIRED_NODE_BASELINE_LABELS,
    kubeFetch = null, // optional test hook for hermetic in-process K8S API tests
  }) {
    this.mode = 'in_cluster'
    this.clusterId = clusterId
    this.namespace = assertNamespace(namespace || 'vm2api')
    this.serviceDomain = serviceDomain || 'cluster.local'
    this.apiUrl =
      apiUrl ||
      (process.env.KUBERNETES_SERVICE_HOST && process.env.KUBERNETES_SERVICE_PORT
        ? `https://${process.env.KUBERNETES_SERVICE_HOST}:${process.env.KUBERNETES_SERVICE_PORT}`
        : 'https://kubernetes.default.svc')
    this.saTokenPath = saTokenPath
    this.caPath = caPath
    this.requiredNodeLabels = requiredNodeLabels
    this._kubeFetch = kubeFetch
  }

  _readSaToken() {
    try {
      return fs.readFileSync(this.saTokenPath, 'utf8').trim()
    } catch {
      return ''
    }
  }

  _readCa() {
    try {
      return fs.readFileSync(this.caPath)
    } catch {
      return undefined
    }
  }

  async _kubeRequest(method, apiPath, body = null, { timeoutMs = K8S_CONTROL_TIMEOUT_MS, signal = null } = {}) {
    if (this._kubeFetch) {
      return this._kubeFetch({ method, path: apiPath, body, namespace: this.namespace })
    }
    const token = this._readSaToken()
    if (!token) {
      throw new K8sClientError(503, 'k8s_sa_token_missing', `service account token not found at ${this.saTokenPath}`)
    }
    const url = new URL(apiPath, this.apiUrl)
    const ca = this._readCa()
    const payload = body == null ? null : Buffer.from(JSON.stringify(body), 'utf8')
    const mod = url.protocol === 'http:' ? http : https
    const headers = {
      Authorization: `Bearer ${token}`,
      Accept: 'application/json',
      ...(payload ? { 'Content-Type': 'application/json', 'Content-Length': String(payload.length) } : {}),
    }
    const res = await new Promise((resolve, reject) => {
      const req = mod.request(
        {
          protocol: url.protocol,
          hostname: url.hostname,
          port: url.port || (url.protocol === 'http:' ? 80 : 443),
          path: `${url.pathname}${url.search}`,
          method,
          headers,
          ...(ca ? { ca } : {}),
          signal,
        },
        resolve,
      )
      const timer = setTimeout(
        () => req.destroy(new K8sClientError(504, 'k8s_api_timeout', 'K8S API timeout')),
        timeoutMs,
      )
      timer.unref?.()
      req.once('close', () => clearTimeout(timer))
      req.once('error', (err) =>
        reject(new K8sClientError(502, 'k8s_api_unreachable', err?.message || 'K8S API error')),
      )
      if (payload) req.write(payload)
      req.end()
    })
    const out = await readJsonResponse(res)
    return out
  }

  async health(opts) {
    const res = await this._kubeRequest('GET', `/api/v1/namespaces/${this.namespace}/pods?limit=1`, null, opts)
    const reachable = res.status >= 200 && res.status < 300
    return {
      cluster_id: this.clusterId,
      allowed_namespaces: [this.namespace],
      kube_reachable: reachable,
      mode: 'in_cluster',
      capabilities: ['k8s_in_cluster_v1', 'crag_slot_v1', 'gemini_shard_v1', 'isolation_proof_v1', 'node_preflight_v1'],
    }
  }

  async preflightNodes(opts) {
    const res = await this._kubeRequest('GET', '/api/v1/nodes', null, opts)
    if (res.status < 200 || res.status >= 300) {
      throw new K8sClientError(res.status || 502, 'k8s_preflight_failed', 'failed to list K8S nodes')
    }
    const items = Array.isArray(res.body?.items) ? res.body.items : []
    const evaluation = evaluateNodeBaseline({
      nodes: items,
      requiredLabels: this.requiredNodeLabels,
    })
    return {
      ok: evaluation.ok,
      verified_nodes: evaluation.verified_nodes,
      rejected_nodes: evaluation.rejected_nodes,
      required_labels: evaluation.required_labels,
      unschedulable_reason: evaluation.unschedulable_reason,
    }
  }

  async listWorkloads(namespace = this.namespace, opts) {
    const ns = assertNamespace(namespace)
    if (ns !== this.namespace) {
      throw new K8sClientError(
        403,
        'namespace_forbidden',
        `in-cluster client is scoped strictly to namespace ${this.namespace}`,
      )
    }
    const selector = encodeURIComponent(`app.kubernetes.io/managed-by=vm2api,vm2api.org/cluster-id=${this.clusterId}`)
    const res = await this._kubeRequest(
      'GET',
      `/apis/apps/v1/namespaces/${ns}/statefulsets?labelSelector=${selector}`,
      null,
      opts,
    )
    const items = Array.isArray(res.body?.items) ? res.body.items : []
    return {
      items: items.map((s) => ({
        workload_name: s?.metadata?.name,
        kind: s?.metadata?.labels?.['vm2api.org/kind'] || 'unknown',
        logical_id: s?.metadata?.labels?.['vm2api.org/logical-id'] || '',
        replicas: s?.spec?.replicas ?? 0,
        ready_replicas: s?.status?.readyReplicas ?? 0,
      })),
    }
  }

  async reconcileCragSlot(slotId, spec = {}, { namespace = this.namespace, ...opts } = {}) {
    const ns = assertNamespace(namespace)
    if (ns !== this.namespace) {
      throw new K8sClientError(403, 'namespace_forbidden', `namespace ${ns} not allowed`)
    }
    const id = assertLogicalId(slotId, 'slot_id')
    const workloadName = cragWorkloadName(id)
    const serviceName = workloadName
    const port = Number(spec.port || 17880)
    const endpointHost =
      spec.endpoint_host ||
      headlessPodDns({ workloadName, serviceName, namespace: ns, serviceDomain: this.serviceDomain })

    if (spec.require_verified_nodes !== false) {
      const preflight = await this.preflightNodes(opts)
      if (!preflight.ok) {
        throw new K8sClientError(
          409,
          'node_baseline_unverified',
          preflight.unschedulable_reason || 'no verified dedicated worker nodes available',
          { preflight },
        )
      }
    }

    const svcBody = {
      apiVersion: 'v1',
      kind: 'Service',
      metadata: {
        name: serviceName,
        namespace: ns,
        labels: {
          'app.kubernetes.io/managed-by': 'vm2api',
          'vm2api.org/cluster-id': this.clusterId,
          'vm2api.org/kind': 'crag-slot',
          'vm2api.org/logical-id': id,
        },
      },
      spec: {
        clusterIP: 'None',
        publishNotReadyAddresses: false,
        selector: { 'vm2api.org/workload': workloadName },
        ports: [{ name: 'http', port, targetPort: port }],
      },
    }
    const existingSvc = await this._kubeRequest('GET', `/api/v1/namespaces/${ns}/services/${serviceName}`, null, opts)
    if (existingSvc.status === 404) {
      await this._kubeRequest('POST', `/api/v1/namespaces/${ns}/services`, svcBody, opts)
    }

    const stsBody = buildManagedStatefulSet({
      clusterId: this.clusterId,
      namespace: ns,
      kind: 'crag-slot',
      logicalId: id,
      workloadName,
      serviceName,
      port,
      image: spec.image || 'ghcr.io/dofastted/vm2api-crag-v2:latest',
      nodeSelector: { ...this.requiredNodeLabels, ...(spec.node_selector || {}) },
      licenseSecretName: spec.license_secret_name || `vm2api-crag-slot-${id}`,
      terminationGraceSeconds: Number(spec.termination_grace_seconds || 120),
      readinessPath: '/healthz',
    })
    const existingSts = await this._kubeRequest(
      'GET',
      `/apis/apps/v1/namespaces/${ns}/statefulsets/${workloadName}`,
      null,
      opts,
    )
    let created = false
    let updated = false
    if (existingSts.status === 404) {
      await this._kubeRequest('POST', `/apis/apps/v1/namespaces/${ns}/statefulsets`, stsBody, opts)
      created = true
    } else {
      await this._kubeRequest('PUT', `/apis/apps/v1/namespaces/${ns}/statefulsets/${workloadName}`, stsBody, opts)
      updated = true
    }
    const status = await this.statusCragSlot(id, { namespace: ns, ...opts })
    return {
      created,
      updated,
      workload_name: workloadName,
      service_name: serviceName,
      pod_name: status.pod_name || `${workloadName}-0`,
      pod_uid: status.pod_uid || null,
      node_name: status.node_name || null,
      ready: Boolean(status.ready),
      endpoint_host: status.endpoint_host || endpointHost,
      endpoint_port: port,
    }
  }

  async statusCragSlot(slotId, { namespace = this.namespace, ...opts } = {}) {
    return this._workloadStatus(
      'crag-slot',
      assertLogicalId(slotId, 'slot_id'),
      cragWorkloadName(slotId),
      namespace,
      17880,
      opts,
    )
  }

  async drainCragSlot(slotId, { namespace = this.namespace, ...opts } = {}) {
    return this._drainWorkload(cragWorkloadName(slotId), namespace, opts)
  }

  async deleteCragSlot(slotId, { namespace = this.namespace, ...opts } = {}) {
    return this._deleteWorkload(cragWorkloadName(slotId), namespace, opts)
  }

  async reconcileGeminiShard(shardId, spec = {}, { namespace = this.namespace, ...opts } = {}) {
    const ns = assertNamespace(namespace)
    if (ns !== this.namespace) {
      throw new K8sClientError(403, 'namespace_forbidden', `namespace ${ns} not allowed`)
    }
    const id = assertLogicalId(shardId, 'shard_id')
    const workloadName = geminiWorkloadName(id)
    const serviceName = workloadName
    const port = Number(spec.port || 17890)
    const endpointHost =
      spec.endpoint_host ||
      headlessPodDns({ workloadName, serviceName, namespace: ns, serviceDomain: this.serviceDomain })

    if (spec.require_verified_nodes !== false) {
      const preflight = await this.preflightNodes(opts)
      if (!preflight.ok) {
        throw new K8sClientError(
          409,
          'node_baseline_unverified',
          preflight.unschedulable_reason || 'no verified dedicated worker nodes available',
          { preflight },
        )
      }
    }

    const svcBody = {
      apiVersion: 'v1',
      kind: 'Service',
      metadata: {
        name: serviceName,
        namespace: ns,
        labels: {
          'app.kubernetes.io/managed-by': 'vm2api',
          'vm2api.org/cluster-id': this.clusterId,
          'vm2api.org/kind': 'gemini-shard',
          'vm2api.org/logical-id': id,
        },
      },
      spec: {
        clusterIP: 'None',
        publishNotReadyAddresses: false,
        selector: { 'vm2api.org/workload': workloadName },
        ports: [{ name: 'http', port, targetPort: port }],
      },
    }
    const existingSvc = await this._kubeRequest('GET', `/api/v1/namespaces/${ns}/services/${serviceName}`, null, opts)
    if (existingSvc.status === 404) {
      await this._kubeRequest('POST', `/api/v1/namespaces/${ns}/services`, svcBody, opts)
    }

    const stsBody = buildManagedStatefulSet({
      clusterId: this.clusterId,
      namespace: ns,
      kind: 'gemini-shard',
      logicalId: id,
      workloadName,
      serviceName,
      port,
      image: spec.image || 'ghcr.io/dofastted/vm2api-craggemini:latest',
      nodeSelector: { ...this.requiredNodeLabels, ...(spec.node_selector || {}) },
      licenseSecretName: spec.license_secret_name || `vm2api-gemini-shard-${id}`,
      terminationGraceSeconds: Number(spec.termination_grace_seconds || 180),
      readinessPath: '/readyz',
    })
    const existingSts = await this._kubeRequest(
      'GET',
      `/apis/apps/v1/namespaces/${ns}/statefulsets/${workloadName}`,
      null,
      opts,
    )
    let created = false
    let updated = false
    if (existingSts.status === 404) {
      await this._kubeRequest('POST', `/apis/apps/v1/namespaces/${ns}/statefulsets`, stsBody, opts)
      created = true
    } else {
      await this._kubeRequest('PUT', `/apis/apps/v1/namespaces/${ns}/statefulsets/${workloadName}`, stsBody, opts)
      updated = true
    }
    const status = await this.statusGeminiShard(id, { namespace: ns, ...opts })
    return {
      created,
      updated,
      workload_name: workloadName,
      service_name: serviceName,
      pod_name: status.pod_name || `${workloadName}-0`,
      pod_uid: status.pod_uid || null,
      node_name: status.node_name || null,
      ready: Boolean(status.ready),
      endpoint_host: status.endpoint_host || endpointHost,
      endpoint_port: port,
    }
  }

  async statusGeminiShard(shardId, { namespace = this.namespace, ...opts } = {}) {
    return this._workloadStatus(
      'gemini-shard',
      assertLogicalId(shardId, 'shard_id'),
      geminiWorkloadName(shardId),
      namespace,
      17890,
      opts,
    )
  }

  async drainGeminiShard(shardId, { namespace = this.namespace, ...opts } = {}) {
    return this._drainWorkload(geminiWorkloadName(shardId), namespace, opts)
  }

  async deleteGeminiShard(shardId, { namespace = this.namespace, ...opts } = {}) {
    return this._deleteWorkload(geminiWorkloadName(shardId), namespace, opts)
  }

  async _workloadStatus(kind, logicalId, workloadName, namespace, defaultPort, opts) {
    const ns = assertNamespace(namespace)
    const podName = `${workloadName}-0`
    const podRes = await this._kubeRequest('GET', `/api/v1/namespaces/${ns}/pods/${podName}`, null, opts)
    if (podRes.status === 404) {
      return {
        exists: false,
        workload_name: workloadName,
        pod_name: podName,
        pod_uid: null,
        node_name: null,
        phase: 'Absent',
        ready: false,
        endpoint_host: headlessPodDns({
          workloadName,
          serviceName: workloadName,
          namespace: ns,
          serviceDomain: this.serviceDomain,
        }),
        endpoint_port: defaultPort,
      }
    }
    const pod = podRes.body || {}
    const conds = Array.isArray(pod?.status?.conditions) ? pod.status.conditions : []
    const ready = conds.some((c) => c.type === 'Ready' && c.status === 'True')
    const schedCond = conds.find((c) => c.type === 'PodScheduled' && c.status === 'False')
    return {
      exists: true,
      kind,
      logical_id: logicalId,
      workload_name: workloadName,
      pod_name: pod?.metadata?.name || podName,
      pod_uid: pod?.metadata?.uid || null,
      node_name: pod?.spec?.nodeName || null,
      phase: pod?.status?.phase || 'Unknown',
      ready,
      unschedulable: Boolean(schedCond),
      unschedulable_reason: schedCond?.message || schedCond?.reason || null,
      endpoint_host:
        pod?.status?.podIP ||
        headlessPodDns({ workloadName, serviceName: workloadName, namespace: ns, serviceDomain: this.serviceDomain }),
      endpoint_port: defaultPort,
    }
  }

  async _drainWorkload(workloadName, namespace, opts) {
    const ns = assertNamespace(namespace)
    const podRes = await this._kubeRequest('GET', `/api/v1/namespaces/${ns}/pods/${workloadName}-0`, null, opts)
    const prevUid = podRes.status === 200 ? podRes.body?.metadata?.uid || null : null
    await this._kubeRequest(
      'PATCH',
      `/apis/apps/v1/namespaces/${ns}/statefulsets/${workloadName}/scale`,
      { spec: { replicas: 0 } },
      opts,
    )
    return { drained: true, workload_name: workloadName, previous_pod_uid: prevUid }
  }

  async _deleteWorkload(workloadName, namespace, opts) {
    const ns = assertNamespace(namespace)
    await this._kubeRequest('DELETE', `/apis/apps/v1/namespaces/${ns}/statefulsets/${workloadName}`, null, opts)
    await this._kubeRequest('DELETE', `/api/v1/namespaces/${ns}/services/${workloadName}`, null, opts)
    return { deleted: true, workload_name: workloadName }
  }

  async syncSecret(kind, targetId, payload, { namespace = this.namespace, ...opts } = {}) {
    const ns = assertNamespace(namespace)
    if (ns !== this.namespace) {
      throw new K8sClientError(403, 'namespace_forbidden', `namespace ${ns} not allowed`)
    }
    if (kind !== 'crag-slot' && kind !== 'gemini-shard') {
      throw new K8sClientError(400, 'invalid_secret_target', 'invalid secret kind')
    }
    const id = assertLogicalId(targetId, 'target_id')
    const secretName = `vm2api-${kind}-${id}`
    const dataMap = {}
    for (const [k, v] of Object.entries(payload?.string_data || payload?.data || {})) {
      dataMap[k] = Buffer.from(String(v), 'utf8').toString('base64')
    }
    const secretBody = {
      apiVersion: 'v1',
      kind: 'Secret',
      type: 'Opaque',
      metadata: {
        name: secretName,
        namespace: ns,
        labels: {
          'app.kubernetes.io/managed-by': 'vm2api',
          'vm2api.org/cluster-id': this.clusterId,
          'vm2api.org/kind': kind,
          'vm2api.org/logical-id': id,
        },
      },
      data: dataMap,
    }
    const existing = await this._kubeRequest('GET', `/api/v1/namespaces/${ns}/secrets/${secretName}`, null, opts)
    if (existing.status === 404) {
      await this._kubeRequest('POST', `/api/v1/namespaces/${ns}/secrets`, secretBody, opts)
    } else {
      await this._kubeRequest('PUT', `/api/v1/namespaces/${ns}/secrets/${secretName}`, secretBody, opts)
    }
    const digest = crypto.createHash('sha256').update(JSON.stringify(dataMap)).digest('hex')
    return { secret_name: secretName, keys: Object.keys(dataMap).sort(), sha256: digest }
  }

  async _inspectNodeFencing(nodeName, opts) {
    if (!nodeName) return { fenced: false, readyStatus: '' }
    const nodeRes = await this._kubeRequest('GET', `/api/v1/nodes/${encodeURIComponent(nodeName)}`, null, opts)
    if (nodeRes.status < 200 || nodeRes.status >= 300) return { fenced: false, readyStatus: '' }
    const node = nodeRes.body || {}
    const fenced = node?.metadata?.annotations?.['vm2api.org/node-fenced'] === 'true'
    const readyCond = (node?.status?.conditions || []).find((c) => c.type === 'Ready')
    return { fenced, readyStatus: readyCond?.status || '' }
  }

  async checkControlPlaneHolderIsolation(previous, current) {
    if (previous.namespace !== this.namespace || previous.uid === current.uid) {
      return { isolated: false, reason: 'previous_leader_isolation_unproven' }
    }
    const pod = await this._kubeRequest(
      'GET',
      `/api/v1/namespaces/${this.namespace}/pods/${encodeURIComponent(previous.name)}`,
    )
    if (pod.status !== 200 && pod.status !== 404) {
      throw new K8sClientError(pod.status, 'k8s_isolation_check_failed', 'failed to inspect previous control-plane Pod')
    }
    const statuses = pod.body?.status?.containerStatuses
    if (
      pod.status === 200 &&
      pod.body?.metadata?.uid === previous.uid &&
      pod.body?.spec?.nodeName === previous.node &&
      ['Succeeded', 'Failed'].includes(pod.body?.status?.phase) &&
      statuses?.some((container) => container.name === 'vm2api') &&
      statuses.every((container) => container.state?.terminated && !container.state.running)
    ) {
      return { isolated: true, proof_type: 'pod_terminated_and_detached' }
    }
    // Ready=Unknown, force deletion, and name reuse do not stop the old process.
    if (previous.node !== current.node) {
      const node = await this._inspectNodeFencing(previous.node)
      if (node.fenced) return { isolated: true, proof_type: 'node_fenced' }
      if (node.readyStatus === 'Unknown') {
        return { isolated: false, reason: 'node_heartbeat_timeout_not_isolation_proof' }
      }
    }
    return { isolated: false, reason: 'previous_leader_isolation_unproven' }
  }

  async checkIsolationProof(
    kind,
    targetId,
    { previousPodUid = '', previousNodeName = '', namespace = this.namespace, ...opts } = {},
  ) {
    const ns = assertNamespace(namespace)
    if (ns !== this.namespace) {
      throw new K8sClientError(403, 'namespace_forbidden', `namespace ${ns} not allowed`)
    }
    const id = assertLogicalId(targetId, 'target_id')
    const workloadName = kind === 'gemini-shard' ? geminiWorkloadName(id) : cragWorkloadName(id)
    const podRes = await this._kubeRequest('GET', `/api/v1/namespaces/${ns}/pods/${workloadName}-0`, null, opts)
    if (podRes.status === 404) {
      // D4: A deleted Pod record (e.g. force-delete during partition) is NOT execution isolation proof.
      // Only affirmative old-node fencing proves the prior instance cannot keep serving.
      if (previousNodeName) {
        const nodeCheck = await this._inspectNodeFencing(previousNodeName, opts)
        if (nodeCheck.fenced) {
          return {
            isolated: true,
            proof_type: 'node_fenced',
            reason: 'old node confirmed fenced by infrastructure annotation',
            previous_pod_uid: previousPodUid || null,
            active_pod_uid: null,
            active_node_name: previousNodeName,
          }
        }
        if (nodeCheck.readyStatus === 'Unknown') {
          return {
            isolated: false,
            proof_type: 'node_heartbeat_timeout_not_isolation_proof',
            reason: 'pod record absent while old node heartbeat is Unknown (not isolation proof)',
            previous_pod_uid: previousPodUid || null,
            active_pod_uid: null,
            active_node_name: previousNodeName,
          }
        }
      }
      return {
        isolated: false,
        proof_type: 'pod_record_absent_unproven',
        reason: 'pod record absent without affirmative old-node fencing or graceful drain confirmation',
        previous_pod_uid: previousPodUid || null,
        active_pod_uid: null,
        active_node_name: previousNodeName || null,
      }
    }
    if (podRes.status < 200 || podRes.status >= 300) {
      throw new K8sClientError(
        podRes.status || 502,
        'k8s_isolation_check_failed',
        'failed to inspect pod for isolation',
      )
    }
    const pod = podRes.body || {}
    const uid = pod?.metadata?.uid || null
    const phase = pod?.status?.phase || 'Unknown'
    const nodeName = pod?.spec?.nodeName || null
    if (!previousPodUid) {
      return {
        isolated: false,
        proof_type: 'unproven',
        reason: 'previous_pod_uid is required to verify isolation proof',
        previous_pod_uid: null,
        active_pod_uid: uid,
        active_node_name: nodeName,
      }
    }
    if (uid === previousPodUid) {
      const containerStatuses = Array.isArray(pod?.status?.containerStatuses) ? pod.status.containerStatuses : []
      const allTerminated =
        containerStatuses.length === 0 ||
        containerStatuses.every((cs) => Boolean(cs?.state?.terminated) && !cs?.state?.running)
      if ((phase === 'Succeeded' || phase === 'Failed') && allTerminated) {
        return {
          isolated: true,
          proof_type: 'pod_terminated_and_detached',
          reason: `previous pod terminated (${phase})`,
          previous_pod_uid: previousPodUid,
          active_pod_uid: null,
          active_node_name: nodeName,
        }
      }
      const targetNode = nodeName || previousNodeName
      if (targetNode) {
        const nodeCheck = await this._inspectNodeFencing(targetNode, opts)
        if (nodeCheck.fenced) {
          return {
            isolated: true,
            proof_type: 'node_fenced',
            reason: 'old node confirmed fenced by infrastructure annotation',
            previous_pod_uid: previousPodUid,
            active_pod_uid: null,
            active_node_name: targetNode,
          }
        }
        if (nodeCheck.readyStatus === 'Unknown') {
          return {
            isolated: false,
            proof_type: 'node_heartbeat_timeout_not_isolation_proof',
            reason: 'node heartbeat timeout is not isolation proof',
            previous_pod_uid: previousPodUid,
            active_pod_uid: uid,
            active_node_name: targetNode,
          }
        }
      }
      return {
        isolated: false,
        proof_type: 'old_pod_still_running',
        reason: `previous pod ${previousPodUid} is still ${phase}`,
        previous_pod_uid: previousPodUid,
        active_pod_uid: uid,
        active_node_name: nodeName,
      }
    }
    // D4: StatefulSet Pod name reuse / UID replacement does NOT prove the old Pod stopped.
    if (previousNodeName && previousNodeName !== nodeName) {
      const nodeCheck = await this._inspectNodeFencing(previousNodeName, opts)
      if (nodeCheck.fenced) {
        return {
          isolated: true,
          proof_type: 'node_fenced',
          reason: 'old node confirmed fenced by infrastructure annotation',
          previous_pod_uid: previousPodUid,
          active_pod_uid: uid,
          active_node_name: nodeName,
        }
      }
      if (nodeCheck.readyStatus === 'Unknown') {
        return {
          isolated: false,
          proof_type: 'node_heartbeat_timeout_not_isolation_proof',
          reason: 'pod name reused while old node heartbeat is Unknown (not isolation proof)',
          previous_pod_uid: previousPodUid,
          active_pod_uid: uid,
          active_node_name: nodeName,
        }
      }
    }
    return {
      isolated: false,
      proof_type: 'pod_name_reused',
      reason: 'pod UID changed without affirmative old-node fencing or graceful drain confirmation',
      previous_pod_uid: previousPodUid,
      active_pod_uid: uid,
      active_node_name: nodeName,
    }
  }

  /**
   * Direct in-cluster HTTP/SSE call to a specific Headless Service pod endpoint
   * (fresh TCP connection per request, never random Service load-balancing).
   */
  dispatchStream({
    endpointHost,
    endpointPort,
    subpath,
    method = 'POST',
    headers = {},
    body = null,
    internalToken = '',
    kind = 'crag',
    timeoutMs = 180_000,
    timeoutMode = 'first-byte',
    signal = null,
    onRequestStarted = null,
    beforeSend = null,
  }) {
    if (!endpointHost || !endpointPort) {
      return Promise.reject(new K8sClientError(503, 'k8s_endpoint_missing', 'workload endpoint host/port not resolved'))
    }
    beforeSend?.()
    const cleanSub = String(subpath || '').startsWith('/') ? String(subpath) : `/${String(subpath || '')}`
    const payload =
      body == null
        ? null
        : Buffer.isBuffer(body)
          ? body
          : Buffer.from(typeof body === 'string' ? body : JSON.stringify(body), 'utf8')
    const reqHeaders = {
      Host: `${endpointHost}:${endpointPort}`,
      Connection: 'close',
      ...headers,
    }
    if (internalToken) {
      reqHeaders['X-Kin-Internal-Token'] = internalToken
      if (kind === 'crag') reqHeaders['X-Internal-Token'] = internalToken
    }
    if (payload != null) {
      const hasCt = Object.keys(reqHeaders).some((k) => k.toLowerCase() === 'content-type')
      if (!hasCt) reqHeaders['content-type'] = 'application/json'
      reqHeaders['content-length'] = String(payload.length)
    }
    return new Promise((resolve, reject) => {
      let timer = null
      let settled = false
      const clearTimer = () => {
        if (timer) {
          clearTimeout(timer)
          timer = null
        }
      }
      const onAbort = () => {
        if (req && !req.destroyed) req.destroy(new K8sClientError(499, 'ABORT_ERR', 'request aborted'))
      }
      const req = http.request(
        {
          host: endpointHost,
          port: Number(endpointPort),
          method,
          path: cleanSub,
          agent: false,
          headers: reqHeaders,
        },
        (res) => {
          if (timeoutMode === 'first-byte') clearTimer()
          if (settled) return
          settled = true
          res.once('close', () => signal?.removeEventListener('abort', onAbort))
          if (timeoutMode !== 'first-byte') {
            res.once('end', clearTimer)
            res.once('close', clearTimer)
          }
          resolve(res)
        },
      )
      if (timeoutMs > 0) {
        timer = setTimeout(() => {
          req.destroy(
            new K8sClientError(504, 'k8s_workload_timeout', `workload request timed out after ${timeoutMs}ms`),
          )
        }, timeoutMs)
        timer.unref?.()
      }
      req.once('error', (err) => {
        if (settled) return
        settled = true
        clearTimer()
        if (signal) signal.removeEventListener('abort', onAbort)
        reject(
          err instanceof K8sClientError
            ? err
            : new K8sClientError(502, 'k8s_workload_unreachable', err?.message || 'workload error'),
        )
      })
      if (onRequestStarted) {
        req.once('socket', (socket) => {
          if (socket.connecting) socket.once('connect', onRequestStarted)
          else onRequestStarted()
        })
      }
      if (signal) {
        if (signal.aborted) {
          onAbort()
          return
        }
        signal.addEventListener('abort', onAbort, { once: true })
      }
      if (payload) req.write(payload)
      req.end()
    })
  }
}

export function buildManagedStatefulSet({
  clusterId,
  namespace,
  kind,
  logicalId,
  workloadName,
  serviceName,
  port,
  image,
  nodeSelector,
  licenseSecretName,
  terminationGraceSeconds = 120,
  readinessPath = '/healthz',
}) {
  const labels = {
    'app.kubernetes.io/managed-by': 'vm2api',
    'vm2api.org/cluster-id': clusterId,
    'vm2api.org/kind': kind,
    'vm2api.org/logical-id': logicalId,
    'vm2api.org/workload': workloadName,
  }
  return {
    apiVersion: 'apps/v1',
    kind: 'StatefulSet',
    metadata: { name: workloadName, namespace, labels },
    spec: {
      serviceName,
      replicas: 1,
      podManagementPolicy: 'OrderedReady',
      selector: { matchLabels: { 'vm2api.org/workload': workloadName } },
      template: {
        metadata: { labels },
        spec: {
          automountServiceAccountToken: false,
          terminationGracePeriodSeconds: terminationGraceSeconds,
          nodeSelector,
          securityContext: { runAsNonRoot: true, runAsUser: 1000, runAsGroup: 1000, fsGroup: 1000 },
          initContainers: [
            {
              name: 'prepare-license',
              image,
              securityContext: {
                privileged: false,
                allowPrivilegeEscalation: false,
                runAsNonRoot: true,
                capabilities: { drop: ['ALL'] },
              },
              command: [
                '/bin/sh',
                '-eu',
                '-c',
                'mkdir -p /run/kin/crag-license && chmod 0700 /run/kin/crag-license && for f in /secret-license/*; do [ -f "$f" ] || continue; cp -L "$f" "/run/kin/crag-license/$(basename "$f")"; chmod 0600 "/run/kin/crag-license/$(basename "$f")"; done',
              ],
              volumeMounts: [
                { name: 'license-secret', mountPath: '/secret-license', readOnly: true },
                { name: 'license-runtime', mountPath: '/run/kin/crag-license' },
              ],
            },
          ],
          containers: [
            {
              name: kind,
              image,
              ports: [{ name: 'http', containerPort: port }],
              securityContext: {
                privileged: false,
                allowPrivilegeEscalation: false,
                runAsNonRoot: true,
                capabilities: { drop: ['ALL'] },
              },
              lifecycle: {
                preStop: { exec: { command: ['/bin/sh', '-c', 'sleep 5'] } },
              },
              readinessProbe: {
                httpGet: { path: readinessPath, port },
                initialDelaySeconds: 2,
                periodSeconds: 5,
              },
              volumeMounts: [{ name: 'license-runtime', mountPath: '/run/kin/crag-license' }],
            },
          ],
          volumes: [
            { name: 'license-secret', secret: { secretName: licenseSecretName, optional: true } },
            { name: 'license-runtime', emptyDir: { medium: 'Memory', sizeLimit: '16Mi' } },
          ],
        },
      },
    },
  }
}
