import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import crypto from 'node:crypto'
import { once } from 'node:events'
import fs from 'node:fs'
import http from 'node:http'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { DatabaseSync } from 'node:sqlite'
import { setTimeout as delay } from 'node:timers/promises'
import { createDatabase } from '../../src/lib/db/database.mjs'
import { K8sClustersRepo } from '../../src/lib/db/repos/k8s-clusters-repo.mjs'
import {
  checkPayloadOperationAllowed,
  cragSlotTargetKey,
  geminiAccountTargetKey,
  geminiShardTargetKey,
  headlessPodDns,
  localSlotTargetKey,
  parseTargetKey,
  sshSlotTargetKey,
} from '../../src/lib/cluster/k8s-target.mjs'
import { evaluateNodeBaseline, evaluateSeatRecovery } from '../../src/lib/cluster/k8s-seat-fencing.mjs'
import { ControlPlaneFencer } from '../../src/lib/cluster/k8s-control-plane-lease.mjs'
import {
  ExternalGateK8sClient,
  InClusterK8sClient,
  K8sClientError,
  connectPinnedTls,
  probeK8sGateCert,
} from '../../src/lib/cluster/k8s-client.mjs'
import { K8sClusterManager, newK8sToken } from '../../src/lib/cluster/k8s-manager.mjs'
import { createK8sClusterRoutes } from '../../src/lib/cluster/k8s-routes.mjs'
import { bindPlacement, unbindPlacement } from '../../src/lib/cluster/placement.mjs'
import { slotHost } from '../../src/lib/vm/slot-host.mjs'
import { createDirectCragClient } from '../../src/lib/gemini/direct-client.mjs'
import { createGeminiScheduler } from '../../src/lib/gemini/scheduler.mjs'
import { callWorkerPost, workerHealth } from '../../src/lib/transport/go-worker-client.mjs'
import { notifyRustKernelCredentialsSync } from '../../src/lib/transport/rust-kernel-client.mjs'
import { api, seedVm, startGateway } from '../harness.mjs'

const MIGRATION_081 = fs.readFileSync(
  new URL('../../src/lib/db/migrations/081_k8s_clusters.sql', import.meta.url),
  'utf8',
)
const PG_MIGRATION_022 = fs.readFileSync(
  new URL('../../src/lib/db/pg/pg-migrations/022_k8s_clusters.sql', import.meta.url),
  'utf8',
)

function openTestRepo() {
  const db = new DatabaseSync(':memory:')
  db.exec('PRAGMA foreign_keys = ON;')
  db.exec(MIGRATION_081)
  return { db, repo: new K8sClustersRepo(db) }
}

function startJsonHttpServer(handler) {
  return new Promise((resolve) => {
    const server = http.createServer(handler)
    server.listen(0, '127.0.0.1', () => {
      const addr = server.address()
      resolve({ server, port: addr.port, url: `http://127.0.0.1:${addr.port}` })
    })
  })
}

function closeServer(server) {
  return new Promise((resolve) => server.close(() => resolve()))
}

test('SQLite 081 and PG 022 migrations define matching K8S cluster tables and repo never leaks secrets', () => {
  for (const table of [
    'k8s_clusters',
    'k8s_workloads',
    'k8s_gemini_accounts',
    'control_plane_leases',
    'control_plane_inflight_ledger',
  ]) {
    assert.match(MIGRATION_081, new RegExp(`CREATE TABLE IF NOT EXISTS ${table}\\b`), `sqlite missing ${table}`)
    assert.match(PG_MIGRATION_022, new RegExp(`CREATE TABLE IF NOT EXISTS ${table}\\b`), `pg missing ${table}`)
  }

  const { repo } = openTestRepo()
  const adminTok = newK8sToken()
  const dispatchTok = newK8sToken()
  const certPin = crypto.randomBytes(32).toString('hex')
  const created = repo.insertCluster({
    id: 'k8s-ext-a',
    label: 'Ext Cluster A',
    mode: 'external_gate',
    namespace: 'vm2api',
    gate_address: '203.0.113.10',
    gate_port: 7791,
    gate_cert_sha256: certPin,
    gate_admin_token: adminTok,
    gate_dispatch_token: dispatchTok,
  })
  assert.equal(created.id, 'k8s-ext-a')
  assert.equal('gate_admin_token' in created, false)
  assert.equal('gate_dispatch_token' in created, false)
  const listed = repo.listClusters()
  assert.equal(listed.length, 1)
  assert.equal(JSON.stringify(listed).includes(adminTok), false)
  assert.equal(JSON.stringify(listed).includes(dispatchTok), false)

  const secrets = repo.getClusterSecrets('k8s-ext-a')
  assert.equal(secrets.gateAdminToken, adminTok)
  assert.equal(secrets.gateDispatchToken, dispatchTok)
})

test('canonical cluster-qualified target keys isolate identically named slots/shards across clusters and payload gate rejects old payloads', () => {
  const c1Slot = cragSlotTargetKey('k8s-a', 'slot-01')
  const c2Slot = cragSlotTargetKey('k8s-b', 'slot-01')
  assert.notEqual(c1Slot, c2Slot)
  assert.deepEqual(parseTargetKey(c1Slot), {
    backend: 'k8s',
    kind: 'crag_slot',
    clusterId: 'k8s-a',
    slotId: 'slot-01',
    key: 'k8s:k8s-a:crag:slot-01',
  })

  const g1 = geminiAccountTargetKey('k8s-a', 'shard-01', 'acc-1')
  const g2 = geminiAccountTargetKey('k8s-b', 'shard-01', 'acc-1')
  assert.notEqual(g1, g2)
  assert.deepEqual(parseTargetKey(g1), {
    backend: 'k8s',
    kind: 'gemini_account',
    clusterId: 'k8s-a',
    shardId: 'shard-01',
    accountId: 'acc-1',
    key: 'k8s:k8s-a:gemini:shard-01:acc-1',
  })
  assert.equal(parseTargetKey(sshSlotTargetKey('vps-1', 'slot-01')).backend, 'ssh')
  assert.equal(parseTargetKey(localSlotTargetKey('slot-01')).backend, 'local')
  assert.equal(
    headlessPodDns({ workloadName: 'vm2api-crag-slot-01', serviceName: 'vm2api-crag-slot-01', namespace: 'vm2api' }),
    'vm2api-crag-slot-01-0.vm2api-crag-slot-01.vm2api.svc.cluster.local',
  )

  // Old payload lacking cluster_tcp_v1 must be rejected for K8S Gemini TCP dispatch.
  const denied = checkPayloadOperationAllowed('k8s_gemini_tcp_dispatch', ['multi_process_pool_v1'])
  assert.equal(denied.allowed, false)
  assert.equal(denied.code, 'payload_capability_unsupported')
  assert.equal(checkPayloadOperationAllowed('k8s_gemini_tcp_dispatch', ['cluster_tcp_v1']).allowed, true)
})

test('D4 seat recovery fencing enforces affirmative isolation proof, valid license, and manual-disable preservation', () => {
  // 1. Planned drain & node change with affirmative termination proof + valid license -> auto-recover.
  const ok = evaluateSeatRecovery({
    existingPodUid: 'uid-old',
    candidatePodUid: 'uid-new',
    isolationProof: { isolated: true, proof_type: 'pod_terminated_and_detached' },
    licenseValid: true,
    deviceBindingValid: true,
  })
  assert.equal(ok.allowDispatch, true)
  assert.equal(ok.seatState, 'active')
  assert.equal(ok.activePodUid, 'uid-new')

  // 2. Network partition, force-deleted Pod record (404), and Pod name reuse are NEVER isolation proof.
  const partition = evaluateSeatRecovery({
    existingPodUid: 'uid-old',
    candidatePodUid: 'uid-new',
    isolationProof: { isolated: true, proof_type: 'node_heartbeat_timeout_not_isolation_proof' },
    licenseValid: true,
    deviceBindingValid: true,
  })
  assert.equal(partition.allowDispatch, false)
  assert.equal(partition.seatState, 'recovery_paused')
  assert.equal(partition.reason, 'node_heartbeat_timeout_not_isolation_proof')

  const podAbsent = evaluateSeatRecovery({
    existingPodUid: 'uid-old',
    candidatePodUid: 'uid-new',
    isolationProof: { isolated: true, proof_type: 'pod_record_absent_unproven' },
    licenseValid: true,
    deviceBindingValid: true,
  })
  assert.equal(podAbsent.allowDispatch, false)
  assert.equal(podAbsent.seatState, 'recovery_paused')
  assert.equal(podAbsent.reason, 'pod_record_absent_unproven')

  const podReused = evaluateSeatRecovery({
    existingPodUid: 'uid-old',
    candidatePodUid: 'uid-new',
    isolationProof: { isolated: true, proof_type: 'pod_name_reused' },
    licenseValid: true,
    deviceBindingValid: true,
  })
  assert.equal(podReused.allowDispatch, false)
  assert.equal(podReused.seatState, 'recovery_paused')
  assert.equal(podReused.reason, 'pod_name_reused')
  const badLic = evaluateSeatRecovery({
    existingPodUid: 'uid-old',
    candidatePodUid: 'uid-new',
    isolationProof: { isolated: true, proof_type: 'node_fenced' },
    licenseValid: false,
    deviceBindingValid: true,
  })
  assert.equal(badLic.allowDispatch, false)
  assert.equal(badLic.seatState, 'recovery_paused')
  assert.equal(badLic.reason, 'license_invalid')

  // 4. Admin manual disable is never cleared by automatic recovery.
  const manual = evaluateSeatRecovery({
    existingPodUid: 'uid-old',
    candidatePodUid: 'uid-new',
    isolationProof: { isolated: true, proof_type: 'pod_terminated_and_detached' },
    licenseValid: true,
    enabled: false,
  })
  assert.equal(manual.allowDispatch, false)
  assert.equal(manual.seatState, 'manual_paused')
  assert.equal(manual.reason, 'admin_disabled')
})

test('D6 dedicated worker node baseline admission rejects unverified nodes without relaxing policy', () => {
  const denied = evaluateNodeBaseline({
    nodes: [
      {
        metadata: { name: 'node-unverified', labels: { 'vm2api.org/crag-sandbox-verified': 'true' } },
        status: { conditions: [{ type: 'Ready', status: 'True' }] },
      },
    ],
  })
  assert.equal(denied.ok, false)
  assert.equal(denied.verified_nodes.length, 0)
  assert.equal(denied.rejected_nodes.length, 1)
  assert.ok(denied.rejected_nodes[0].reasons.includes('missing_label:vm2api.org/egress-isolated=true'))

  const allowed = evaluateNodeBaseline({
    nodes: [
      {
        metadata: {
          name: 'node-verified',
          labels: {
            'vm2api.org/crag-sandbox-verified': 'true',
            'vm2api.org/egress-isolated': 'true',
          },
        },
        status: { conditions: [{ type: 'Ready', status: 'True' }] },
      },
    ],
  })
  assert.equal(allowed.ok, true)
  assert.equal(allowed.verified_nodes[0].name, 'node-verified')
})

test('D5 single-active control-plane fencing blocks unproven takeover, preserves pre-crash occupancy, and prevents double metering', async () => {
  const { repo } = openTestRepo()
  let clock = 1_760_000_000_000

  const cp1 = new ControlPlaneFencer({
    repo,
    holderId: 'cp-pod-1',
    leaseTtlMs: 10_000,
    now: () => clock,
  })
  const act1 = await cp1.activate()
  assert.equal(act1.ok, true)
  assert.equal(act1.fencingEpoch, 1)
  assert.equal(cp1.ready, true)

  // Accept an in-flight turn on cp1 and simulate abrupt crash (no clean release).
  const targetKey = cragSlotTargetKey('k8s-local', 'slot-01')
  cp1.beginTurn({ requestId: 'req-inflight-1', targetType: 'crag_slot', targetKey })
  cp1.stop({ release: false })

  // Even after lease TTL expires, cp2 MUST NOT take over if previous holder isolation is unproven
  // (including lease_timeout_only)!
  clock += 20_000
  let isolationProof = {
    isolated: false,
    proof_type: 'lease_timeout_only',
    reason: 'previous_leader_isolation_unproven',
  }
  const cp2 = new ControlPlaneFencer({
    repo,
    holderId: 'cp-pod-2',
    leaseTtlMs: 10_000,
    checkPreviousHolderIsolated: async () => isolationProof,
    now: () => clock,
  })
  const blocked = await cp2.activate()
  assert.equal(blocked.ok, false)
  assert.equal(blocked.reason, 'previous_leader_isolation_unproven')
  assert.equal(cp2.ready, false)
  assert.throws(
    () => cp2.assertDispatchAllowed('req-new'),
    (err) => err.code === 'control_plane_not_ready',
  )

  // Even if isolated: true is claimed with proof_type: 'lease_timeout_only', it MUST still be rejected.
  isolationProof = { isolated: true, proof_type: 'lease_timeout_only' }
  const stillBlocked = await cp2.activate()
  assert.equal(stillBlocked.ok, false)
  assert.equal(cp2.ready, false)

  // Once old holder is provably isolated, cp2 activates at epoch 2 and preserves conservative occupancy.
  isolationProof = { isolated: true, proof_type: 'pod_terminated_and_detached' }
  const act2 = await cp2.activate()
  assert.equal(act2.ok, true)
  assert.equal(act2.fencingEpoch, 2)
  assert.equal(cp2.ready, true)
  assert.equal(cp2.conservativeOccupancy(targetKey), 1)

  // Already-accepted requestId is fenced against duplicate dispatch and metered at most once.
  assert.throws(
    () => cp2.assertDispatchAllowed('req-inflight-1'),
    (err) => err.code === 'duplicate_accepted_turn',
  )
  const firstMeter = cp2.completeTurn('req-inflight-1')
  assert.equal(firstMeter.shouldMeter, true)
  const secondMeter = cp2.completeTurn('req-inflight-1')
  assert.equal(secondMeter.shouldMeter, false)
  assert.equal(cp2.conservativeOccupancy(targetKey), 0)
  cp2.stop({ release: true })
})

test('D5 replaces a running gateway with CRAG and Gemini in flight', { timeout: 50_000 }, async (t) => {
  const scheduler = process.env.KIN_SCHEDULER_BIN || new URL('../../bin/kin-scheduler', import.meta.url).pathname
  const apiKernel = process.env.KIN_API_KERNEL_BIN || new URL('../../bin/kin-api-kernel', import.meta.url).pathname
  if (![scheduler, apiKernel].every((bin) => fs.existsSync(bin)))
    return t.skip('local scheduler and API kernel binaries required')
  const project = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-d5-'))
  const dataDir = path.join(project, 'data')
  fs.mkdirSync(dataDir)
  const tokenPath = path.join(project, 'sa-token')
  fs.writeFileSync(tokenPath, 'test-service-account')
  const apiWrapper = path.join(project, 'run-api-kernel')
  const schedulerWrapper = path.join(project, 'run-kin-scheduler')
  fs.writeFileSync(apiWrapper, '#!/bin/sh\nprintf "%s\\n" "$$" >> "$D5_API_PIDS"\nexec "$D5_API_BIN" "$@"\n', {
    mode: 0o700,
  })
  fs.writeFileSync(
    schedulerWrapper,
    '#!/bin/sh\nprintf "%s\\n" "$$" >> "$D5_API_PIDS"\nexec "$D5_SCHEDULER_BIN" "$@"\n',
    { mode: 0o700 },
  )
  const db = createDatabase({ dataDir })
  const repo = new K8sClustersRepo(db)
  const children = []
  const servers = []
  const kill = async ({ child, pidFile }) => {
    if (child && child.exitCode == null && child.signalCode == null) {
      const exited = once(child, 'exit')
      child.kill('SIGKILL')
      await exited
    }
    if (fs.existsSync(pidFile)) {
      for (const pid of fs.readFileSync(pidFile, 'utf8').trim().split('\n').map(Number).filter(Boolean)) {
        try {
          if (!fs.readFileSync(`/proc/${pid}/cmdline`, 'utf8').includes(project)) continue
          process.kill(pid, 'SIGTERM')
        } catch (err) {
          if (err.code !== 'ESRCH' && err.code !== 'ENOENT') throw err
        }
      }
    }
  }
  t.after(async () => {
    await Promise.all(children.map(kill))
    for (const server of servers) {
      server.closeAllConnections()
      await closeServer(server)
    }
    db.close()
    fs.rmSync(project, { recursive: true, force: true })
  })

  const cragKey = cragSlotTargetKey('d5', 'slot-01')
  const shardKey = geminiShardTargetKey('d5', 'shard-01')
  const accountKey = geminiAccountTargetKey('d5', 'shard-01', 'acc-1')
  const otherCragKey = cragSlotTargetKey('d5', 'slot-02')
  const otherGeminiKey = geminiAccountTargetKey('d5', 'shard-01', 'acc-2')
  for (const id of ['slot-02', 'slot-01']) {
    const vm = seedVm({ project, id })
    Object.assign(vm, { placement_kind: 'k8s', k8s_cluster_id: 'd5', k8s_slot_id: id })
    vm.policy = { ...vm.policy, maxConcurrency: 1, concurrencyOverride: true }
    vm.claude.account_uuid = `account-${id}`
    fs.writeFileSync(path.join(project, 'vms', `${id}.json`), JSON.stringify(vm))
  }
  const routing = JSON.parse(fs.readFileSync(new URL('../../src/config/routing.json', import.meta.url), 'utf8'))
  Object.assign(routing.gemini.pool, { max_concurrency_per_account: 1, queue_timeout_ms: 250 })
  fs.mkdirSync(path.join(project, 'config'))
  fs.writeFileSync(path.join(project, 'config', 'routing.json'), JSON.stringify(routing))
  repo.insertCluster({ id: 'd5', label: 'D5', mode: 'in_cluster', namespace: 'vm2api' })

  let oldPodTerminated = false
  const kube = await startJsonHttpServer((req, res) => {
    const pod = req.url === '/api/v1/namespaces/vm2api/pods/controller-1'
    const node = req.url === '/api/v1/nodes/node-1'
    if (req.headers.authorization !== 'Bearer test-service-account' || (!pod && !node)) {
      res.writeHead(404).end('{}')
      return
    }
    res.writeHead(200, { 'content-type': 'application/json' }).end(
      JSON.stringify(
        pod
          ? {
              metadata: { uid: 'old-uid' },
              spec: { nodeName: 'node-1' },
              status: oldPodTerminated
                ? {
                    phase: 'Failed',
                    containerStatuses: [{ name: 'vm2api', state: { terminated: { exitCode: 137 } } }],
                  }
                : { phase: 'Running' },
            }
          : { status: { conditions: [{ type: 'Ready', status: 'Unknown' }] } },
      ),
    )
  })
  servers.push(kube.server)
  const hits = []
  const token = newK8sToken()
  let hold = true
  let disconnect = false
  const stillExecuting = new Set()
  const failedCancellations = new Set()
  const upstream = await startJsonHttpServer(async (req, res) => {
    if (req.headers['x-kin-internal-token'] !== token) return res.writeHead(401).end('{}')
    if (req.url.endsWith('/cancel')) {
      const chunks = []
      for await (const chunk of req) chunks.push(chunk)
      const { request_id: id } = JSON.parse(Buffer.concat(chunks))
      if (stillExecuting.has(id)) failedCancellations.add(id)
      return res.writeHead(200, { 'content-type': 'application/json' }).end('{"cancelled":false}')
    }
    if (!req.url.endsWith('/messages'))
      return res.writeHead(200, { 'content-type': 'application/json' }).end('{"ok":true,"runtime_variant":"crag-v2"}')
    const gemini = req.url.includes('/accounts/')
    const bufs = []
    for await (const b of req) bufs.push(b)
    const input = JSON.parse(Buffer.concat(bufs))
    hits.push(input.request_id)
    if (disconnect) {
      stillExecuting.add(input.request_id)
      // Exercise CRAG's pre-header failure and Gemini's committed stream failure.
      if (gemini) res.writeHead(200, { 'content-type': 'text/event-stream' }).flushHeaders()
      setTimeout(() => res.destroy(), 30).unref()
      return
    }
    const frame = (data) => `data: ${JSON.stringify(data)}\n\n`
    if (gemini || hold || input.stream || input.body?.stream) {
      res.writeHead(200, { 'content-type': 'text/event-stream' })
      res.flushHeaders()
      if (hold) return
      if (gemini)
        return res.end(
          frame({
            candidates: [{ content: { role: 'model', parts: [{ text: 'gemini-d5' }] }, finishReason: 'STOP' }],
            usageMetadata: { promptTokenCount: 10, candidatesTokenCount: 3, totalTokenCount: 13 },
          }),
        )
      return res.end(
        [
          {
            type: 'message_start',
            message: {
              type: 'message',
              role: 'assistant',
              id: 'msg_d5',
              model: 'claude-sonnet-4-5',
              content: [],
              usage: { input_tokens: 10 },
            },
          },
          { type: 'content_block_start', index: 0, content_block: { type: 'text', text: '' } },
          { type: 'content_block_delta', index: 0, delta: { type: 'text_delta', text: 'crag-d5' } },
          { type: 'content_block_stop', index: 0 },
          { type: 'message_delta', delta: { stop_reason: 'end_turn' }, usage: { output_tokens: 3 } },
          { type: 'message_stop' },
        ]
          .map(frame)
          .join(''),
      )
    }
    res.writeHead(200, { 'content-type': 'application/json' }).end(
      JSON.stringify({
        type: 'message',
        role: 'assistant',
        id: 'msg_d5',
        model: 'claude-sonnet-4-5',
        content: [{ type: 'text', text: 'crag-d5' }],
        stop_reason: 'end_turn',
        usage: { input_tokens: 10, output_tokens: 3 },
      }),
    )
  })
  servers.push(upstream.server)
  for (const [id, kind, logicalId] of [
    [cragKey, 'crag_slot', 'slot-01'],
    [otherCragKey, 'crag_slot', 'slot-02'],
    [shardKey, 'gemini_shard', 'shard-01'],
  ]) {
    repo.upsertWorkload({
      id,
      kind,
      cluster_id: 'd5',
      logical_id: logicalId,
      namespace: 'vm2api',
      workload_name: logicalId,
      service_name: logicalId,
      endpoint_host: '127.0.0.1',
      port: upstream.port,
      internal_token: token,
      license_valid: true,
    })
  }
  const disabledKey = geminiAccountTargetKey('d5', 'shard-01', 'acc-off')
  for (const [id, account_id, enabled, model] of [
    [accountKey, 'acc-1', true, 'gemini-4-neon'],
    [otherGeminiKey, 'acc-2', true, 'gemini-4-hydrogen'],
    [disabledKey, 'acc-off', false, 'gemini-4-neon'],
  ]) {
    repo.upsertGeminiAccount({
      id,
      cluster_id: 'd5',
      shard_id: 'shard-01',
      account_id,
      enabled,
      license_valid: true,
      models: [model],
    })
  }

  const boot = async (id, uid) => {
    const pidFile = path.join(project, `worker-pids-${id}`)
    const proc = { pidFile }
    children.push(proc)
    const gateway = await startGateway({
      project,
      readyMs: 16_000,
      env: {
        KIN_CRS_MOCK: '0',
        KIN_SCHEDULER_BIN: schedulerWrapper,
        D5_SCHEDULER_BIN: scheduler,
        KIN_API_KERNEL_BIN: apiWrapper,
        D5_API_BIN: apiKernel,
        D5_API_PIDS: pidFile,
        VM2API_CRAG_SHOP_AUTO_ACTIVATION: '0',
        VM2API_DB_DRIVER: 'sqlite',
        VM2API_K8S_FENCING: '1',
        VM2API_K8S_API_URL: kube.url,
        VM2API_K8S_SA_TOKEN_PATH: tokenPath,
        POD_NAMESPACE: 'vm2api',
        POD_NAME: `controller-${id}`,
        POD_UID: uid,
        NODE_NAME: `node-${id}`,
      },
    })
    Object.assign(gateway, proc)
    proc.child = gateway.child
    return gateway
  }
  const ready = async (gateway) => {
    const r = await fetch(`${gateway.baseUrl}/readyz`)
    return { httpStatus: r.status, ...(await r.json()) }
  }
  const schedulerLoads = () =>
    new Promise((resolve, reject) => {
      const req = http.get(
        {
          socketPath: path.join(dataDir, 'run', 'scheduler.sock'),
          path: '/internal/v1/live',
          headers: {
            'x-kin-internal-token': fs.readFileSync(path.join(dataDir, 'run', 'scheduler.token'), 'utf8').trim(),
          },
        },
        async (res) => {
          try {
            const buffer = []
            for await (const chunk of res) buffer.push(chunk)
            assert.equal(res.statusCode, 200, Buffer.concat(buffer).toString())
            const byKey = new Map(JSON.parse(Buffer.concat(buffer)).nodes.map((node) => [node.node_key, node]))
            resolve([byKey.get('claude_vm:slot-01'), byKey.get(`gemini_env:${accountKey}`)])
          } catch (err) {
            reject(err)
          }
        },
      )
      req.on('error', reject)
    })
  const until = async (read, accept, explanation) => {
    const deadline = Date.now() + 5_000
    let value
    do {
      value = await read()
      if (accept(value)) return value
      await delay(20)
    } while (Date.now() < deadline)
    assert.fail(`${explanation}: ${JSON.stringify(value)}`)
  }
  const inferenceCalls = (gateway, { vmId = 'slot-01', model = 'gemini-4-neon' } = {}) => [
    () =>
      api(gateway, 'POST', '/v1/messages', {
        headers: { 'x-kin-vm': vmId },
        body: { model: 'claude-sonnet-4-5', max_tokens: 64, messages: [{ role: 'user', content: 'say hello' }] },
      }),
    () =>
      api(gateway, 'POST', `/v1beta/models/${model}:generateContent`, {
        body: { contents: [{ role: 'user', parts: [{ text: 'say hello' }] }] },
      }),
  ]
  const infer = (gateway, opts) => inferenceCalls(gateway, opts).map((call) => call())
  const old = await boot(1, 'old-uid')
  const first = await until(
    () => ready(old),
    (r) => r.httpStatus === 200,
    `epoch 1 not ready: ${old.stderr()}`,
  )
  assert.equal(first.fencing.fencing_epoch, 1)
  const early = []
  const pending = Promise.allSettled(
    infer(old).map((req) =>
      req.then((r) => {
        early.push(r.text)
        return r
      }),
    ),
  )
  const stale = await until(
    () => ({ turns: repo.listOpenInflightTurns(), hits, early }),
    ({ turns }) => turns.length === 2 && turns.every((row) => row.state === 'committed'),
    'two real commits required before crash',
  )
  await kill(old)
  await pending

  const successor = await boot(2, 'new-uid')
  const blocked = await until(
    () => ready(successor),
    (r) => r.reason === 'node_heartbeat_timeout_not_isolation_proof',
    'heartbeat must not activate',
  )
  assert.equal(blocked.httpStatus, 503)
  for (const response of await Promise.all(infer(successor))) assert.equal(response.status, 429)
  assert.equal(hits.length, 2)

  oldPodTerminated = true
  const active = await until(
    () => ready(successor),
    (r) => r.httpStatus === 200,
    'affirmative proof must activate',
  )
  assert.equal(active.fencing.fencing_epoch, 2)
  assert.deepEqual(active.fencing.reconciled_open_targets, { [cragKey]: 1, [accountKey]: 1 })
  assert.equal(repo.getGeminiAccount(disabledKey).enabled, false)
  assert.deepEqual(
    repo
      .listOpenInflightTurns()
      .map((row) => row.request_id)
      .sort(),
    stale.turns.map((row) => row.request_id).sort(),
  )

  hold = false
  const start = hits.length
  await until(
    schedulerLoads,
    (nodes) => nodes.every((node) => node?.external_in_flight === 1 && node.max_concurrency === 1),
    'Rust scheduler must count both recovered turns against a limit of one',
  )
  const rejected = await Promise.all(infer(successor))
  for (const response of rejected) assert.ok([429, 503, 529].includes(response.status), response.text)
  assert.equal(hits.length, start, 'a recovered turn at capacity must not open another upstream request')
  const checkSuccess = async (requests) => {
    const [crag, gemini] = await Promise.all(requests)
    assert.equal(
      crag.status,
      200,
      `${crag.text} | scheduler: ${JSON.stringify(crag.status === 200 ? null : await schedulerLoads())}`,
    )
    assert.match(crag.text, /crag-d5/)
    assert.equal(gemini.status, 200, gemini.text)
    assert.match(gemini.text, /gemini-d5/)
  }
  await checkSuccess(infer(successor, { vmId: 'slot-02', model: 'gemini-4-hydrogen' }))
  const otherTurns = hits.slice(start).map((id) => repo.getInflightTurn(id))
  assert.deepEqual(otherTurns.map((row) => row.target_key).sort(), [otherCragKey, otherGeminiKey].sort())
  assert.ok(otherTurns.every((row) => row.state === 'completed' && row.metered))
  assert.equal(repo.listOpenInflightTurns().length, 2, 'independent targets do not release unknown occupancy')

  // Supply terminal truth through the same guarded DB transition as the fencer; the mock kernels do not reconnect old streams.
  for (const turn of stale.turns) {
    const settlement = {
      requestId: turn.request_id,
      leaseName: 'vm2api-control-plane',
      holderId: active.fencing.holder_id,
      fencingEpoch: active.fencing.fencing_epoch,
      aborted: false,
    }
    const now = new Date().toISOString()
    assert.equal(repo.settleInflightTurn(settlement, now), true)
    assert.equal(repo.settleInflightTurn(settlement, now), false)
  }
  assert.deepEqual((await ready(successor)).fencing.reconciled_open_targets, {})
  await until(
    schedulerLoads,
    (nodes) => nodes.every((node) => node?.effective_in_flight === 0 && !node.kernel_busy),
    'Rust scheduler must release settled capacity',
  )
  await checkSuccess(infer(successor))
  const settled = hits.slice(start + 2).map((id) => repo.getInflightTurn(id))
  assert.deepEqual(settled.map((row) => row.target_key).sort(), [cragKey, accountKey].sort())
  assert.ok(settled.every((row) => row.state === 'completed' && row.metered))
  assert.deepEqual(repo.listOpenInflightTurns(), [])

  disconnect = true
  const cut = await Promise.all(infer(successor))
  for (const response of cut) assert.ok(response.status >= 400, response.text)
  disconnect = false
  const stranded = repo.listOpenInflightTurns()
  assert.deepEqual(stranded.map((row) => row.target_key).sort(), [cragKey, accountKey].sort())
  assert.ok(stranded.every((row) => row.state === 'reconciled' && !row.metered))
  const strandedIds = stranded.map((row) => row.request_id).sort()
  await until(
    () => [...failedCancellations].sort(),
    (ids) => ids.length === 2,
    'both cancellations must fail',
  )
  assert.deepEqual([...failedCancellations].sort(), strandedIds)
  const callsBeforeRetry = hits.length
  for (const response of await Promise.all(infer(successor))) {
    assert.ok([429, 503, 529].includes(response.status), response.text)
  }
  assert.equal(hits.length, callsBeforeRetry, 'a disconnect and failed cancellation must not free either target')
  assert.deepEqual([...stillExecuting].sort(), strandedIds)
  await checkSuccess(infer(successor, { vmId: 'slot-02', model: 'gemini-4-hydrogen' }))
})

test('multi-cluster K8S dispatch isolates identically named CRAG slots and Gemini shards + supports SSE streaming and cancel', async (t) => {
  const { repo } = openTestRepo()
  const tokA = newK8sToken()
  const tokB = newK8sToken()
  const gemTokA = newK8sToken()
  const gemTokB = newK8sToken()

  const hits = { cragA: 0, cragB: 0, gemA: [], gemB: [], gemACancelled: [] }

  const mkCragServer = (label, expectedToken) =>
    startJsonHttpServer((req, res) => {
      if (req.headers['x-kin-internal-token'] !== expectedToken) {
        res.writeHead(401, { 'content-type': 'application/json' })
        res.end(JSON.stringify({ ok: false, error: 'unauthorized' }))
        return
      }
      hits[label] += 1
      if (req.url === '/internal/health') {
        res.writeHead(200, { 'content-type': 'application/json' })
        res.end(JSON.stringify({ ok: true, runtime_variant: 'crag-v2', cluster_label: label }))
        return
      }
      res.writeHead(200, { 'content-type': 'application/json' })
      res.end(JSON.stringify({ ok: true, served_by: label, path: req.url }))
    })

  const mkGeminiShard = (label, expectedToken) =>
    startJsonHttpServer((req, res) => {
      if (req.headers['x-kin-internal-token'] !== expectedToken) {
        res.writeHead(401, { 'content-type': 'application/json' })
        res.end(JSON.stringify({ error: { code: 'unauthorized', message: 'invalid internal token' } }))
        return
      }
      let raw = ''
      req.on('data', (c) => {
        raw += c
      })
      req.on('end', () => {
        const body = raw ? JSON.parse(raw) : {}
        if (req.url.endsWith('/cancel')) {
          hits.gemACancelled.push({ path: req.url, request_id: body.request_id })
          res.writeHead(200, { 'content-type': 'application/json' })
          res.end(JSON.stringify({ ok: true }))
          return
        }
        hits[label].push({ path: req.url, model: body.model, request_id: body.request_id })
        res.writeHead(200, { 'content-type': 'text/event-stream' })
        res.write(`data: ${JSON.stringify({ type: 'delta', text: `from-${label}:${req.url}` })}\n\n`)
        res.end(`data: ${JSON.stringify({ type: 'done' })}\n\n`)
      })
    })

  const cragA = await mkCragServer('cragA', tokA)
  const cragB = await mkCragServer('cragB', tokB)
  const gemA = await mkGeminiShard('gemA', gemTokA)
  const gemB = await mkGeminiShard('gemB', gemTokB)
  t.after(async () => {
    await Promise.all([
      closeServer(cragA.server),
      closeServer(cragB.server),
      closeServer(gemA.server),
      closeServer(gemB.server),
    ])
    unbindPlacement()
  })

  // Stub K8S API servers for two clusters (k8s-a and k8s-b) both running slot-01 and shard-01.
  const stubClient = (portCrag, portGem) => ({
    health: async () => ({ ok: true }),
    preflightNodes: async () => ({ ok: true, verified_nodes: [{ name: 'w1' }], rejected_nodes: [] }),
    reconcileCragSlot: async (slotId) => ({
      created: true,
      updated: false,
      workload_name: `vm2api-crag-${slotId}`,
      service_name: `vm2api-crag-${slotId}`,
      pod_uid: `uid-crag-${portCrag}`,
      node_name: 'w1',
      endpoint_host: '127.0.0.1',
      endpoint_port: portCrag,
    }),
    reconcileGeminiShard: async (shardId) => ({
      created: true,
      updated: false,
      workload_name: `vm2api-gemini-${shardId}`,
      service_name: `vm2api-gemini-${shardId}`,
      pod_uid: `uid-gem-${portGem}`,
      node_name: 'w1',
      endpoint_host: '127.0.0.1',
      endpoint_port: portGem,
    }),
    dispatchStream: (opts) =>
      new InClusterK8sClient({ clusterId: 'test', namespace: 'vm2api', apiUrl: 'http://127.0.0.1:1' }).dispatchStream(
        opts,
      ),
  })

  const clientsByCluster = new Map([
    ['k8s-a', stubClient(cragA.port, gemA.port)],
    ['k8s-b', stubClient(cragB.port, gemB.port)],
  ])
  const mgr = new K8sClusterManager({
    repo,
    clientFactory: (cluster) => clientsByCluster.get(cluster.id),
  })

  mgr.add({ id: 'k8s-a', label: 'Cluster A', mode: 'in_cluster', namespace: 'vm2api' })
  mgr.add({ id: 'k8s-b', label: 'Cluster B', mode: 'in_cluster', namespace: 'vm2api' })

  await mgr.reconcileCragSlot('k8s-a', 'slot-01', { internal_token: tokA, port: cragA.port })
  await mgr.reconcileCragSlot('k8s-b', 'slot-01', { internal_token: tokB, port: cragB.port })
  await mgr.reconcileGeminiShard('k8s-a', 'shard-01', { internal_token: gemTokA, port: gemA.port })
  await mgr.reconcileGeminiShard('k8s-b', 'shard-01', { internal_token: gemTokB, port: gemB.port })

  mgr.upsertGeminiAccount('k8s-a', 'shard-01', { account_id: 'acc-1', models: ['gemini-2.5-pro'], license_valid: true })
  mgr.upsertGeminiAccount('k8s-a', 'shard-01', { account_id: 'acc-2', models: ['gemini-2.5-pro'], license_valid: true })
  mgr.upsertGeminiAccount('k8s-b', 'shard-01', { account_id: 'acc-1', models: ['gemini-2.5-pro'], license_valid: true })

  // Bind placement and verify slotHost + go-worker-client / rust-kernel-client route to exact cluster!
  bindPlacement({ manager: null, projectRoot: os.tmpdir(), k8sManager: mgr })
  const vmA = { id: 'slot-01', placement_kind: 'k8s', k8s_cluster_id: 'k8s-a', k8s_slot_id: 'slot-01' }
  const vmB = { id: 'slot-01', placement_kind: 'k8s', k8s_cluster_id: 'k8s-b', k8s_slot_id: 'slot-01' }
  assert.equal(slotHost(vmA).kind, 'k8s')
  assert.equal(slotHost(vmA).targetKey, 'k8s:k8s-a:crag:slot-01')

  const healthA = await workerHealth({ vm: vmA })
  const healthB = await workerHealth({ vm: vmB })
  assert.equal(healthA.ok, true)
  assert.equal(healthA.cluster_label, 'cragA')
  assert.equal(healthB.ok, true)
  assert.equal(healthB.cluster_label, 'cragB')

  const syncA = await notifyRustKernelCredentialsSync({ vm: vmA }, { reason: 'k8s_test' })
  assert.equal(syncA.ok, true)
  assert.equal(syncA.body.served_by, 'cragA')

  const postB = await callWorkerPost({ vm: vmB }, '/internal/v1/slot/reset', { wipe_disk: true })
  assert.equal(postB.ok, true)
  assert.equal(postB.body.served_by, 'cragB')
  assert.equal(hits.cragA, 2)
  assert.equal(hits.cragB, 2)

  // Verify Gemini direct-client targets exact cluster + shard + account without cross-routing!
  const direct = createDirectCragClient({
    callHost: async () => {
      throw new Error('local python host must not be called for k8s targets')
    },
    resolveK8sTarget: (envId) => mgr.resolveGeminiDirectTarget(envId),
  })
  const tA1 = await direct.resolveTarget({ id: 'k8s:k8s-a:gemini:shard-01:acc-1', model: 'gemini-2.5-pro' })
  const tB1 = await direct.resolveTarget({ id: 'k8s:k8s-b:gemini:shard-01:acc-1', model: 'gemini-2.5-pro' })
  assert.equal(tA1.transport, 'tcp')
  assert.equal(tA1.port, gemA.port)
  assert.equal(tB1.port, gemB.port)

  const readSse = (stream) =>
    new Promise((resolve) => {
      let data = ''
      stream.on('data', (c) => (data += c.toString('utf8')))
      stream.on('end', () => resolve(data))
    })

  const outA = await direct.openDirectStream(tA1, {
    model: 'gemini-2.5-pro',
    requestId: 'req-gem-a1',
    bodyObj: { contents: [{ role: 'user', parts: [{ text: 'hello A' }] }] },
  })
  assert.equal(outA.ok, true)
  const textA = await readSse(outA.res)
  assert.match(textA, /from-gemA:\/internal\/v1\/accounts\/acc-1\/messages/)

  const outB = await direct.openDirectStream(tB1, {
    model: 'gemini-2.5-pro',
    requestId: 'req-gem-b1',
    bodyObj: { contents: [{ role: 'user', parts: [{ text: 'hello B' }] }] },
  })
  assert.equal(outB.ok, true)
  const textB = await readSse(outB.res)
  assert.match(textB, /from-gemB:\/internal\/v1\/accounts\/acc-1\/messages/)

  // Specific request cancel targets exact account on exact shard.
  const cancelled = await direct.cancelDirectTurn(tA1, 'req-gem-a1')
  assert.equal(cancelled, true)
  assert.equal(hits.gemACancelled.length, 1)
  assert.equal(hits.gemACancelled[0].path, '/internal/v1/accounts/acc-1/cancel')
  assert.equal(hits.gemACancelled[0].request_id, 'req-gem-a1')
  direct.close()

  // Verify GeminiScheduler catalog surfaces K8S shard accounts even when host daemon is offline.
  const gemSched = createGeminiScheduler({
    callHost: async () => {
      throw new Error('local host absent in k8s-only deployment')
    },
    k8sClusterManager: mgr,
  })
  const cat = await gemSched.catalog()
  assert.equal(cat.accounts.length, 3)
  assert.ok(cat.accounts.some((a) => a.id === 'k8s:k8s-a:gemini:shard-01:acc-1'))
  assert.ok(cat.accounts.some((a) => a.id === 'k8s:k8s-b:gemini:shard-01:acc-1'))
})

test('failure isolation: revoking/disconnecting one external cluster leaves other K8S cluster healthy + safe seat switch blocks dual-active', async () => {
  const { repo } = openTestRepo()
  const adminA = newK8sToken()
  const dispA = newK8sToken()
  const adminB = newK8sToken()
  const dispB = newK8sToken()
  const pinA = crypto.randomBytes(32).toString('hex')
  const pinB = crypto.randomBytes(32).toString('hex')

  const mgr = new K8sClusterManager({
    repo,
    clientFactory: (cluster) => ({
      health: async () => {
        if (cluster.id === 'k8s-ext-1') throw new K8sClientError(502, 'gate_unreachable', 'gate 1 cut')
        return { ok: true, cluster_id: cluster.id }
      },
    }),
  })
  mgr.add({
    id: 'k8s-ext-1',
    label: 'Ext 1',
    mode: 'external_gate',
    gate_address: '198.51.100.1',
    gate_port: 7791,
    gate_cert_sha256: pinA,
    gate_admin_token: adminA,
    gate_dispatch_token: dispA,
  })
  mgr.add({
    id: 'k8s-ext-2',
    label: 'Ext 2',
    mode: 'external_gate',
    gate_address: '198.51.100.2',
    gate_port: 7791,
    gate_cert_sha256: pinB,
    gate_admin_token: adminB,
    gate_dispatch_token: dispB,
  })

  // Cluster 1 fails, Cluster 2 remains completely unaffected.
  const h1 = await mgr.checkHealth('k8s-ext-1')
  const h2 = await mgr.checkHealth('k8s-ext-2')
  assert.equal(h1.ok, false)
  assert.equal(h2.ok, true)

  // Revoking Cluster 1 clears its stored tokens and blocks client() calls while Cluster 2 still works.
  await mgr.revokeCluster('k8s-ext-1')
  assert.equal(repo.getClusterSecrets('k8s-ext-1').gateAdminToken, null)
  assert.equal(repo.getClusterSecrets('k8s-ext-1').gateDispatchToken, null)
  assert.throws(
    () => mgr.client('k8s-ext-1'),
    (e) => e.code === 'k8s_cluster_revoked',
  )
  assert.equal((await mgr.checkHealth('k8s-ext-2')).ok, true)

  // Safe canary/rollback switch refuses to activate destination if source isolation is unproven.
  let destActivated = false
  await assert.rejects(
    () =>
      mgr.executeSafeSeatSwitch({
        sourceTargetKey: 'k8s:k8s-ext-2:crag:slot-01',
        stopSourceDispatch: async () => {},
        waitSourceDrained: async () => true,
        verifySourceIsolated: async () => ({
          isolated: true,
          proof_type: 'node_heartbeat_timeout_not_isolation_proof',
        }),
        activateDestination: async () => {
          destActivated = true
        },
      }),
    (err) => err.code === 'seat_isolation_unproven',
  )
  assert.equal(destActivated, false)

  // With affirmative isolation proof, switch activates destination in strict order.
  const steps = []
  const switched = await mgr.executeSafeSeatSwitch({
    sourceTargetKey: 'k8s:k8s-ext-2:crag:slot-01',
    stopSourceDispatch: async () => steps.push('stop'),
    waitSourceDrained: async () => {
      steps.push('drain')
      return true
    },
    verifySourceIsolated: async () => {
      steps.push('isolate')
      return { isolated: true, proof_type: 'graceful_drain_confirmed' }
    },
    activateDestination: async () => {
      steps.push('activate')
      return { active: true }
    },
  })
  assert.equal(switched.ok, true)
  assert.deepEqual(steps, ['stop', 'drain', 'isolate', 'activate'])
})

test('K8S panel routes enforce non-secret responses and reject equal admin/dispatch tokens', async () => {
  const { repo } = openTestRepo()
  const mgr = new K8sClusterManager({ repo })
  let last = null
  const routes = createK8sClusterRoutes({
    manager: mgr,
    json: (_res, status, body) => {
      last = { status, body }
      return last
    },
    readBody: async (req) => req._body || {},
    ok: (data) => ({ ok: true, data }),
  })

  const sameTok = newK8sToken()
  await routes.handle(
    {
      method: 'POST',
      _body: {
        id: 'k8s-bad',
        label: 'Bad',
        mode: 'external_gate',
        gate_address: '198.51.100.9',
        gate_cert_sha256: crypto.randomBytes(32).toString('hex'),
        gate_admin_token: sameTok,
        gate_dispatch_token: sameTok,
      },
    },
    {},
    new URL('http://localhost/api/panel/cluster/k8s'),
  )
  assert.equal(last.status, 400)
  assert.equal(last.body.error.code, 'gate_tokens_must_be_distinct')

  await routes.handle(
    {
      method: 'POST',
      _body: {
        id: 'k8s-in',
        label: 'InCluster',
        mode: 'in_cluster',
        namespace: 'vm2api',
      },
    },
    {},
    new URL('http://localhost/api/panel/cluster/k8s'),
  )
  assert.equal(last.status, 201)
  assert.equal(last.body.data.id, 'k8s-in')

  await routes.handle({ method: 'GET' }, {}, new URL('http://localhost/api/panel/cluster/k8s'))
  assert.equal(last.status, 200)
  assert.equal(last.body.data.items.length, 1)
  assert.equal('gate_admin_token' in last.body.data.items[0], false)
  assert.equal('gate_dispatch_token' in last.body.data.items[0], false)
})

test('connectPinnedTls rejects invalid cert pin before opening socket', async () => {
  await assert.rejects(
    () => connectPinnedTls({ host: '127.0.0.1', port: 1, certSha256: 'not-a-pin' }),
    (err) => err.code === 'gate_cert_pin_missing',
  )
})

async function pickFreePort() {
  return new Promise((resolve, reject) => {
    const srv = net.createServer()
    srv.listen(0, '127.0.0.1', () => {
      const { port } = srv.address()
      srv.close(() => resolve(port))
    })
    srv.once('error', reject)
  })
}

async function waitPortOpen(port, timeoutMs = 5000) {
  const deadline = Date.now() + timeoutMs
  while (Date.now() < deadline) {
    const ok = await new Promise((resolve) => {
      const s = net.connect({ host: '127.0.0.1', port }, () => {
        s.destroy()
        resolve(true)
      })
      s.once('error', () => resolve(false))
    })
    if (ok) return
    await new Promise((r) => setTimeout(r, 50))
  }
  throw new Error(`port ${port} did not open within ${timeoutMs}ms`)
}

test('live Node <-> Go kin-k8s-gate pinned TLS 1.3 control auth, K8S API zero-call audit, and CRAG+Gemini SSE dispatch', async (t) => {
  const gateBin = path.resolve(path.dirname(new URL(import.meta.url).pathname), '../../bin/kin-k8s-gate')
  if (!fs.existsSync(gateBin)) {
    t.skip('bin/kin-k8s-gate not built')
    return
  }

  const cragToken = newK8sToken()
  const geminiToken = newK8sToken()
  const adminToken = newK8sToken()
  const dispatchToken = newK8sToken()
  const otherClusterAdminToken = newK8sToken()

  // 1. Fake CRAG-v2 TCP kernel + fake CRAGGemini TCP kernel
  const seenHeaders = { crag: null, gemini: null, geminiCancel: null }
  const cragKernel = http.createServer((req, res) => {
    seenHeaders.crag = req.headers
    if (req.headers['x-kin-internal-token'] !== cragToken) {
      res.writeHead(401, { 'content-type': 'application/json' })
      res.end(JSON.stringify({ error: { code: 'unauthorized' } }))
      return
    }
    if (req.url === '/internal/health') {
      res.writeHead(200, { 'content-type': 'application/json' })
      res.end(JSON.stringify({ ok: true, runtime_variant: 'crag-v2', ready: true }))
      return
    }
    res.writeHead(200, { 'content-type': 'text/event-stream' })
    res.write('event: message_start\ndata: {"source":"live-gate-crag"}\n\n')
    res.end('event: message_stop\ndata: {"ok":true}\n\n')
  })
  await new Promise((r) => cragKernel.listen(0, '127.0.0.1', r))
  const cragPort = cragKernel.address().port

  const geminiKernel = http.createServer((req, res) => {
    if (req.headers['x-kin-internal-token'] !== geminiToken) {
      res.writeHead(401, { 'content-type': 'application/json' })
      res.end(JSON.stringify({ error: { code: 'unauthorized' } }))
      return
    }
    if (req.url === '/internal/v1/accounts/acc-alpha/cancel') {
      seenHeaders.geminiCancel = req.headers
      res.writeHead(200, { 'content-type': 'application/json' })
      res.end(JSON.stringify({ ok: true }))
      return
    }
    seenHeaders.gemini = req.headers
    res.writeHead(200, { 'content-type': 'text/event-stream' })
    res.write('data: {"text":"live-gate-gemini-acc-alpha"}\n\n')
    res.end()
  })
  await new Promise((r) => geminiKernel.listen(0, '127.0.0.1', r))
  const geminiPort = geminiKernel.address().port

  // 2. Fake K8S API server recording every audit call
  const kubeCalls = []
  const stsStore = new Map()
  const secretStore = new Map()
  const kubeApi = http.createServer((req, res) => {
    kubeCalls.push(`${req.method} ${req.url}`)
    const chunks = []
    req.on('data', (c) => chunks.push(c))
    req.on('end', () => {
      const body = chunks.length ? JSON.parse(Buffer.concat(chunks).toString('utf8')) : null
      const u = req.url.split('?')[0]
      if (u === '/version') {
        res.writeHead(200, { 'content-type': 'application/json' })
        res.end(JSON.stringify({ gitVersion: 'v1.31.0-test' }))
        return
      }
      if (u === '/api/v1/nodes') {
        res.writeHead(200, { 'content-type': 'application/json' })
        res.end(
          JSON.stringify({
            items: [
              {
                metadata: {
                  name: 'worker-1',
                  labels: { 'vm2api.org/crag-sandbox-verified': 'true', 'vm2api.org/egress-isolated': 'true' },
                },
                status: { conditions: [{ type: 'Ready', status: 'True' }] },
              },
            ],
          }),
        )
        return
      }
      if (u === '/api/v1/namespaces/vm2api/pods/vm2api-crag-slot-01-0') {
        res.writeHead(200, { 'content-type': 'application/json' })
        res.end(
          JSON.stringify({
            metadata: {
              name: 'vm2api-crag-slot-01-0',
              uid: 'uid-crag-live-1',
              labels: { 'app.kubernetes.io/managed-by': 'vm2api' },
            },
            spec: { nodeName: 'worker-1' },
            status: { phase: 'Running', podIP: '127.0.0.1', conditions: [{ type: 'Ready', status: 'True' }] },
          }),
        )
        return
      }
      if (u === '/api/v1/namespaces/vm2api/pods/vm2api-gemini-shard-01-0') {
        res.writeHead(200, { 'content-type': 'application/json' })
        res.end(
          JSON.stringify({
            metadata: {
              name: 'vm2api-gemini-shard-01-0',
              uid: 'uid-gemini-live-1',
              labels: { 'app.kubernetes.io/managed-by': 'vm2api' },
            },
            spec: { nodeName: 'worker-1' },
            status: { phase: 'Running', podIP: '127.0.0.1', conditions: [{ type: 'Ready', status: 'True' }] },
          }),
        )
        return
      }
      if (u.startsWith('/api/v1/namespaces/vm2api/services')) {
        res.writeHead(req.method === 'POST' ? 201 : 404, { 'content-type': 'application/json' })
        res.end(JSON.stringify(body || {}))
        return
      }
      if (u.startsWith('/apis/apps/v1/namespaces/vm2api/statefulsets')) {
        const key = body?.metadata?.name || u.split('/').pop()
        if (req.method === 'GET') {
          if (!stsStore.has(key)) {
            res.writeHead(404, { 'content-type': 'application/json' })
            res.end(JSON.stringify({ message: 'not found' }))
          } else {
            res.writeHead(200, { 'content-type': 'application/json' })
            res.end(JSON.stringify(stsStore.get(key)))
          }
          return
        }
        stsStore.set(key, body)
        res.writeHead(req.method === 'POST' ? 201 : 200, { 'content-type': 'application/json' })
        res.end(JSON.stringify(body))
        return
      }
      if (u.startsWith('/api/v1/namespaces/vm2api/secrets')) {
        const key = body?.metadata?.name || u.split('/').pop()
        if (req.method === 'GET') {
          if (!secretStore.has(key)) {
            res.writeHead(404, { 'content-type': 'application/json' })
            res.end(JSON.stringify({ message: 'not found' }))
          } else {
            res.writeHead(200, { 'content-type': 'application/json' })
            res.end(JSON.stringify(secretStore.get(key)))
          }
          return
        }
        secretStore.set(key, body)
        res.writeHead(req.method === 'POST' ? 201 : 200, { 'content-type': 'application/json' })
        res.end(JSON.stringify(body))
        return
      }
      res.writeHead(404, { 'content-type': 'application/json' })
      res.end(JSON.stringify({ message: 'not found' }))
    })
  })
  await new Promise((r) => kubeApi.listen(0, '127.0.0.1', r))
  const kubePort = kubeApi.address().port

  // 3. Spawn real Go `bin/kin-k8s-gate`
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-k8s-gate-e2e-'))
  const gatePort = await pickFreePort()
  const cfgPath = path.join(tmpDir, 'gate.json')
  fs.writeFileSync(
    cfgPath,
    JSON.stringify({
      listen: `127.0.0.1:${gatePort}`,
      tls_dir: path.join(tmpDir, 'tls'),
      cluster_id: 'k8s-live-ext',
      allowed_namespaces: ['vm2api'],
      admin_token: adminToken,
      dispatch_token: dispatchToken,
      kube_api_url: `http://127.0.0.1:${kubePort}`,
      kube_token: 'fake-sa-token',
      crag_port: cragPort,
      gemini_port: geminiPort,
    }),
    { mode: 0o600 },
  )
  const gateProc = spawn(gateBin, ['--config', cfgPath], { stdio: 'ignore' })

  try {
    await waitPortOpen(gatePort, 5000)

    // Probe leaf cert SHA-256 over TLS 1.3
    const probed = await probeK8sGateCert({ host: '127.0.0.1', port: gatePort })
    assert.match(probed.cert_sha256, /^[0-9a-f]{64}$/)

    // A. Wrong cert pin MUST reject BEFORE sending any HTTP bytes or hitting K8S API
    kubeCalls.length = 0
    const badPinClient = new ExternalGateK8sClient({
      clusterId: 'k8s-live-ext',
      namespace: 'vm2api',
      gateAddress: '127.0.0.1',
      gatePort,
      gateCertSha256: '0'.repeat(64),
      gateAdminToken: adminToken,
      gateDispatchToken: dispatchToken,
    })
    await assert.rejects(
      () => badPinClient.health(),
      (err) => err.code === 'gate_cert_mismatch',
    )
    assert.equal(kubeCalls.length, 0, 'wrong cert pin must not trigger any K8S API call')

    // B. Valid pin + missing/wrong/dispatch/other-cluster/kernel tokens on control API -> 401 & 0 K8S API calls & no secrets in response
    for (const badTok of [
      '',
      'revoked_admin_token_0123456789abcdef0123456789',
      dispatchToken,
      otherClusterAdminToken,
      cragToken,
    ]) {
      const badAuthClient = new ExternalGateK8sClient({
        clusterId: 'k8s-live-ext',
        namespace: 'vm2api',
        gateAddress: '127.0.0.1',
        gatePort,
        gateCertSha256: probed.cert_sha256,
        gateAdminToken: badTok,
        gateDispatchToken: dispatchToken,
      })
      await assert.rejects(
        () => badAuthClient.syncSecret('crag-slot', 'slot-01', { data: { k: 'CRAG-REJECTED-SECRET-VALUE' } }),
        (err) => {
          assert.equal(err.status, 401)
          assert.equal(JSON.stringify(err.responseBody || '').includes('CRAG-REJECTED-SECRET-VALUE'), false)
          return true
        },
      )
    }
    assert.equal(kubeCalls.length, 0, 'unauthorized control requests must produce zero K8S API calls')
    // C. Register external cluster via K8sClusterManager with valid pin + distinct tokens
    const { repo } = openTestRepo()
    const mgr = new K8sClusterManager({ repo })
    mgr.add({
      id: 'k8s-live-ext',
      label: 'Live External Gate',
      mode: 'external_gate',
      namespace: 'vm2api',
      gate_address: '127.0.0.1',
      gate_port: gatePort,
      gate_cert_sha256: probed.cert_sha256,
      gate_admin_token: adminToken,
      gate_dispatch_token: dispatchToken,
    })

    // Cross-namespace control request MUST be rejected with 403 and 0 K8S calls
    kubeCalls.length = 0
    await assert.rejects(
      () => mgr.client('k8s-live-ext').reconcileCragSlot('slot-01', {}, { namespace: 'kube-system' }),
      (err) => err.status === 403 && err.code === 'namespace_forbidden',
    )
    assert.equal(kubeCalls.length, 0)

    // Secret sync returns metadata only (no plaintext values!)
    const secretMeta = await mgr.client('k8s-live-ext').syncSecret('crag-slot', 'slot-01', {
      data: { 'registration.code': 'CRAG-TOP-SECRET-VALUE' },
    })
    assert.equal(JSON.stringify(secretMeta).includes('CRAG-TOP-SECRET-VALUE'), false)

    // Reconcile CRAG slot idempotently (create then update, only 1 STS)
    const r1 = await mgr.reconcileCragSlot('k8s-live-ext', 'slot-01', { internal_token: cragToken, port: cragPort })
    assert.equal(r1.ok, true)
    assert.equal(r1.created, true)
    const r2 = await mgr.reconcileCragSlot('k8s-live-ext', 'slot-01', { internal_token: cragToken, port: cragPort })
    assert.equal(r2.ok, true)
    assert.equal(r2.updated, true)
    assert.equal(stsStore.size, 1)

    // Reconcile Gemini shard + bind account
    const g1 = await mgr.reconcileGeminiShard('k8s-live-ext', 'shard-01', {
      internal_token: geminiToken,
      port: geminiPort,
    })
    assert.equal(g1.ok, true)
    mgr.upsertGeminiAccount('k8s-live-ext', 'shard-01', {
      account_id: 'acc-alpha',
      proxy_id: 'px-live-1',
      models: ['gemini-2.5-pro'],
      license_valid: true,
    })

    // D. Live CRAG slot SSE stream through pinned TLS 1.3 kin-k8s-gate
    const cragRes = await mgr.dispatchCragSlotRequest(cragSlotTargetKey('k8s-live-ext', 'slot-01'), {
      subpath: '/internal/v1/messages',
      body: { model: 'claude-sonnet-4-5', messages: [{ role: 'user', content: 'hi' }] },
    })
    const cragChunks = []
    for await (const c of cragRes) cragChunks.push(c)
    const cragText = Buffer.concat(cragChunks).toString('utf8')
    assert.match(cragText, /live-gate-crag/)
    assert.equal(seenHeaders.crag['x-kin-gate-dispatch-token'], undefined, 'gate token must be stripped')
    assert.equal(seenHeaders.crag['x-kin-gate-admin-token'], undefined, 'admin token must never reach kernel')
    assert.equal(seenHeaders.crag['x-kin-internal-token'], cragToken)

    // E. Live Gemini shard account SSE stream + cancel through pinned TLS 1.3 kin-k8s-gate
    const directClient = createDirectCragClient({
      callHost: async () => {
        throw new Error('must not call local UDS host')
      },
      resolveK8sTarget: (id) => mgr.resolveGeminiDirectTarget(id),
    })
    const targetKey = geminiAccountTargetKey('k8s-live-ext', 'shard-01', 'acc-alpha')
    const directTarget = await directClient.resolveTarget({ id: targetKey, model: 'gemini-2.5-pro' })
    assert.equal(directTarget.transport, 'k8s_gate')
    const opened = await directClient.openDirectStream(directTarget, {
      model: 'gemini-2.5-pro',
      requestId: 'req_live_gate_001',
      bodyObj: { contents: [{ role: 'user', parts: [{ text: 'hello via live gate' }] }] },
    })
    assert.equal(opened.ok, true)
    const gemChunks = []
    for await (const c of opened.res) gemChunks.push(c)
    assert.match(Buffer.concat(gemChunks).toString('utf8'), /live-gate-gemini-acc-alpha/)
    assert.equal(seenHeaders.gemini['x-kin-gate-dispatch-token'], undefined)
    assert.equal(seenHeaders.gemini['x-kin-internal-token'], geminiToken)

    const cancelled = await directClient.cancelDirectTurn(directTarget, 'req_live_gate_001')
    assert.equal(cancelled, true)
    assert.equal(seenHeaders.geminiCancel['x-kin-gate-dispatch-token'], undefined)
    directClient.close()
  } finally {
    gateProc.kill('SIGTERM')
    cragKernel.close()
    geminiKernel.close()
    kubeApi.close()
    fs.rmSync(tmpDir, { recursive: true, force: true })
  }
})

test('D4 InClusterK8sClient.checkIsolationProof rejects Pod 404 and UID reuse without old-node fencing and pauses seat recovery', async () => {
  let currentPod = null
  let worker1Node = {
    metadata: { name: 'worker-1', annotations: {} },
    status: { conditions: [{ type: 'Ready', status: 'Unknown' }] },
  }
  const savedSecrets = new Map()
  const kubeApi = http.createServer((req, res) => {
    let raw = ''
    req.on('data', (c) => {
      raw += c
    })
    req.on('end', () => {
      const u = (req.url || '').split('?')[0]
      if (u === '/api/v1/namespaces/vm2api/pods/vm2api-crag-slot-01-0') {
        if (!currentPod) {
          res.writeHead(404, { 'content-type': 'application/json' })
          res.end(JSON.stringify({ message: 'not found' }))
          return
        }
        res.writeHead(200, { 'content-type': 'application/json' })
        res.end(JSON.stringify(currentPod))
        return
      }
      if (u === '/api/v1/nodes/worker-1') {
        res.writeHead(200, { 'content-type': 'application/json' })
        res.end(JSON.stringify(worker1Node))
        return
      }
      if (u.startsWith('/api/v1/namespaces/vm2api/secrets')) {
        const body = raw ? JSON.parse(raw) : null
        const name = body?.metadata?.name || u.split('/').pop()
        if (req.method === 'GET') {
          if (!savedSecrets.has(name)) {
            res.writeHead(404, { 'content-type': 'application/json' })
            res.end(JSON.stringify({ message: 'not found' }))
          } else {
            res.writeHead(200, { 'content-type': 'application/json' })
            res.end(JSON.stringify(savedSecrets.get(name)))
          }
          return
        }
        savedSecrets.set(name, body)
        res.writeHead(req.method === 'POST' ? 201 : 200, { 'content-type': 'application/json' })
        res.end(JSON.stringify(body))
        return
      }
      res.writeHead(404, { 'content-type': 'application/json' })
      res.end(JSON.stringify({ message: 'not found' }))
    })
  })
  await new Promise((r) => kubeApi.listen(0, '127.0.0.1', r))
  const kubePort = kubeApi.address().port
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-k8s-d4-'))
  const saTokenPath = path.join(tmpDir, 'token')
  fs.writeFileSync(saTokenPath, 'fake-sa-token', { mode: 0o600 })

  try {
    const inCluster = new InClusterK8sClient({
      clusterId: 'k8s-d4',
      namespace: 'vm2api',
      apiUrl: `http://127.0.0.1:${kubePort}`,
      saTokenPath,
    })
    // Sanity check InClusterK8sClient.syncSecret works and returns metadata only.
    const meta = await inCluster.syncSecret('crag-slot', 'slot-01', { data: { k: 'secret-value-1' } })
    assert.equal(meta.secret_name, 'vm2api-crag-slot-slot-01')
    assert.equal(JSON.stringify(meta).includes('secret-value-1'), false)

    const { repo } = openTestRepo()
    const mgr = new K8sClusterManager({ repo, clientFactory: () => inCluster })
    mgr.add({ id: 'k8s-d4', label: 'D4 Cluster', mode: 'in_cluster', namespace: 'vm2api' })
    repo.upsertWorkload({
      id: cragSlotTargetKey('k8s-d4', 'slot-01'),
      cluster_id: 'k8s-d4',
      kind: 'crag_slot',
      logical_id: 'slot-01',
      namespace: 'vm2api',
      workload_name: 'vm2api-crag-slot-01',
      service_name: 'vm2api-crag-slot-01',
      port: 17880,
      internal_token: newK8sToken(),
      desired_state: 'running',
      seat_state: 'active',
      active_pod_uid: 'uid-old',
      active_node_name: 'worker-1',
      endpoint_host: '10.0.0.1',
      license_valid: true,
      enabled: true,
    })

    // 1. Force-deleted Pod (404) without previousNodeName -> unproven.
    currentPod = null
    const p404NoNode = await inCluster.checkIsolationProof('crag-slot', 'slot-01', { previousPodUid: 'uid-old' })
    assert.equal(p404NoNode.isolated, false)
    assert.equal(p404NoNode.proof_type, 'pod_record_absent_unproven')

    // 2. Force-deleted Pod (404) while old node worker-1 is Ready=Unknown -> seat pauses!
    const r404 = await mgr.evaluateCragSlotRecovery('k8s-d4', 'slot-01', {
      candidatePodUid: 'uid-new',
      candidateNodeName: 'worker-2',
      candidateEndpointHost: '10.0.0.2',
      licenseValid: true,
    })
    assert.equal(r404.decision.allowDispatch, false)
    assert.equal(r404.workload.seat_state, 'recovery_paused')
    assert.equal(r404.workload.active_pod_uid, 'uid-old')

    // 3. StatefulSet recreated pod-0 with new UID on worker-2 while old node worker-1 is unfenced -> seat stays paused!
    worker1Node = {
      metadata: { name: 'worker-1', annotations: {} },
      status: { conditions: [{ type: 'Ready', status: 'True' }] },
    }
    currentPod = {
      metadata: { name: 'vm2api-crag-slot-01-0', uid: 'uid-new' },
      spec: { nodeName: 'worker-2' },
      status: { phase: 'Running' },
    }
    const pReused = await inCluster.checkIsolationProof('crag-slot', 'slot-01', {
      previousPodUid: 'uid-old',
      previousNodeName: 'worker-1',
    })
    assert.equal(pReused.isolated, false)
    assert.equal(pReused.proof_type, 'pod_name_reused')
    const rReused = await mgr.evaluateCragSlotRecovery('k8s-d4', 'slot-01', {
      candidatePodUid: 'uid-new',
      candidateNodeName: 'worker-2',
      candidateEndpointHost: '10.0.0.2',
      licenseValid: true,
    })
    assert.equal(rReused.decision.allowDispatch, false)
    assert.equal(rReused.workload.seat_state, 'recovery_paused')
    assert.equal(rReused.workload.seat_pause_reason, 'pod_name_reused')
    assert.equal(rReused.workload.active_pod_uid, 'uid-old')

    // 4. Old node worker-1 affirmatively fenced -> isolation proven and seat recovers on uid-new/worker-2!
    worker1Node = {
      metadata: { name: 'worker-1', annotations: { 'vm2api.org/node-fenced': 'true' } },
      status: { conditions: [{ type: 'Ready', status: 'Unknown' }] },
    }
    const rFenced = await mgr.evaluateCragSlotRecovery('k8s-d4', 'slot-01', {
      candidatePodUid: 'uid-new',
      candidateNodeName: 'worker-2',
      candidateEndpointHost: '10.0.0.2',
      licenseValid: true,
    })
    assert.equal(rFenced.decision.allowDispatch, true)
    assert.equal(rFenced.workload.seat_state, 'active')
    assert.equal(rFenced.workload.active_pod_uid, 'uid-new')
    assert.equal(rFenced.workload.active_node_name, 'worker-2')

    // 5. Same Pod UID with kubelet-reported terminal phase -> pod_terminated_and_detached.
    worker1Node = {
      metadata: { name: 'worker-1', annotations: {} },
      status: { conditions: [{ type: 'Ready', status: 'True' }] },
    }
    currentPod = {
      metadata: { name: 'vm2api-crag-slot-01-0', uid: 'uid-new' },
      spec: { nodeName: 'worker-2' },
      status: { phase: 'Succeeded', containerStatuses: [{ state: { terminated: { exitCode: 0 } } }] },
    }
    const pTerm = await inCluster.checkIsolationProof('crag-slot', 'slot-01', {
      previousPodUid: 'uid-new',
      previousNodeName: 'worker-2',
    })
    assert.equal(pTerm.isolated, true)
    assert.equal(pTerm.proof_type, 'pod_terminated_and_detached')
  } finally {
    kubeApi.close()
    fs.rmSync(tmpDir, { recursive: true, force: true })
  }
})
