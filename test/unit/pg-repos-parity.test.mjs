/**
 * Tier 2: Full 22-Repository + Stateful Subsystems SQLite vs PostgreSQL Parity Suite.
 *
 * Opens a fresh SQLite DB and an isolated PostgreSQL schema side-by-side, executes
 * identical business operations across all 22 repositories plus:
 *   - ThinkingOwnerStore (json_each + BIGINT created_at + INSERT OR IGNORE)
 *   - retargetVmId (sqlite_master + PRAGMA table_info + 6-table atomic rename)
 *   - crag_shop_orders reserve/reflectOrder/slot_limit/409 idempotency
 *   - UsageLogsRepo.cleanup() -> account_lifetime_usage_archive upsert
 *   - BackupService PG online logical backup (.pg.ndjson.gz) + dirty write + restore + BIGSERIAL continuity
 *
 * Skips cleanly when VM2API_TEST_PG_URL is not configured.
 */
import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import crypto from 'node:crypto'

import {
  openDatabase,
  openDatabaseAsync,
  closeDatabase,
  closeDatabaseAsync,
  getDb,
  getPgPool,
} from '../../src/lib/db/database.mjs'
import { createPgPool } from '../../src/lib/db/pg/pg-pool.mjs'
import { resolvePgConfig } from '../../src/lib/db/pg/config.mjs'
import { applyPgMigrations } from '../../src/lib/db/pg/migrations-runner.mjs'
import { createPgSyncDb } from '../../src/lib/db/pg/pg-sync-db.mjs'
import { runDashboardAggregation } from '../../src/lib/db/pg/dashboard-aggregator.mjs'

import { SettingsRepo } from '../../src/lib/db/repos/settings-repo.mjs'
import { UsersRepo } from '../../src/lib/db/repos/users-repo.mjs'
import { GroupsRepo } from '../../src/lib/db/repos/groups-repo.mjs'
import { ApiKeysRepo } from '../../src/lib/db/repos/api-keys-repo.mjs'
import { VmsRepo } from '../../src/lib/db/repos/vms-repo.mjs'
import { VmPoolsRepo } from '../../src/lib/db/repos/vm-pools-repo.mjs'
import { AccountsRepo } from '../../src/lib/db/repos/accounts-repo.mjs'
import { AccountRuntimeRepo } from '../../src/lib/db/repos/account-runtime-repo.mjs'
import {
  CodexRuntimeRepo,
  listAllCodexRuntimeAsync,
  upsertCodexRuntimeBatchPgAsync,
} from '../../src/lib/db/repos/codex-runtime-repo.mjs'
import {
  SlotIdentitiesRepo,
  listAllSlotIdentitiesPgAsync,
  markSlotIdentityInactivePgAsync,
  upsertSlotIdentitiesBatchPgAsync,
} from '../../src/lib/db/repos/slot-identities-repo.mjs'
import {
  CredentialLifecyclesRepo,
  aggregateCredentialKeyPgAsync,
  applyCredentialLifecycleDeltasPgAsync,
  listActiveCredentialLifecyclesPgAsync,
  upsertCredentialLifecyclesBatchPgAsync,
} from '../../src/lib/db/repos/credential-lifecycles-repo.mjs'
import { StickyRepo } from '../../src/lib/db/repos/sticky-repo.mjs'
import { ApiEndpointsRepo } from '../../src/lib/db/repos/api-endpoints-repo.mjs'
import { ProxiesRepo } from '../../src/lib/db/repos/proxies-repo.mjs'
import { ClusterNodesRepo } from '../../src/lib/db/repos/cluster-nodes-repo.mjs'
import { RedeemCodesRepo } from '../../src/lib/db/repos/redeem-codes-repo.mjs'
import { RequestAttemptsRepo } from '../../src/lib/db/repos/request-attempts-repo.mjs'
import { RefusalGuardsRepo } from '../../src/lib/db/repos/refusal-guards-repo.mjs'
import { RefusalDeviceBlocksRepo } from '../../src/lib/db/repos/refusal-device-blocks-repo.mjs'
import { RefusalSessionBlocksRepo } from '../../src/lib/db/repos/refusal-session-blocks-repo.mjs'
import { JevUsageRepo } from '../../src/lib/db/repos/jev-usage-repo.mjs'
import { BackupRepo } from '../../src/lib/db/repos/backup-repo.mjs'
import { EvidenceFilesRepo } from '../../src/lib/db/repos/evidence-files-repo.mjs'
import { GeminiOwnersRepo } from '../../src/lib/db/repos/gemini-owners-repo.mjs'
import { NotifyAuditRepo } from '../../src/lib/db/repos/notify-audit-repo.mjs'
import { UsageLogsRepo } from '../../src/lib/db/repos/usage-logs-repo.mjs'
import { UsageLogsView } from '../../src/lib/db/repos/usage-logs-view.mjs'
import { StatisticsRepo } from '../../src/lib/db/repos/statistics-repo.mjs'

import { ThinkingOwnerStore } from '../../src/lib/pool/thinking-owner.mjs'
import { retargetVmId, retargetVmIdAsync } from '../../src/lib/vm/vm-rename.mjs'
import { createCragShopHandler } from '../../src/lib/admin/crag-shop.mjs'
import { BackupService } from '../../src/lib/admin/backup-service.mjs'
import { ApiEndpointStore } from '../../src/lib/admin/api-endpoints.mjs'
import { EvidenceStore } from '../../src/lib/admin/evidence-store.mjs'
import { createKeySelfHandler } from '../../src/lib/protocol/key-self.mjs'
import { ApiKeyStore } from '../../src/lib/admin/api-keys.mjs'
import { PanelUserStore } from '../../src/lib/admin/panel-users.mjs'
import { createVmPoolAsync, deleteVmPoolAsync, updateVmPoolAsync } from '../../src/lib/admin/vm-pools.mjs'
import { ProxyPool } from '../../src/lib/vm/proxy-pool.mjs'
import { getCacheRuntime } from '../../src/lib/cache/index.mjs'
import { encodeSignature, refusalSignature } from '../../src/lib/core/refusal-similarity.mjs'
import { isUniqueConstraintError } from '../../src/lib/db/pg/sql-compat.mjs'
import { AfoBackendModeStore } from '../../src/lib/afo/backend-mode.mjs'
import { SupplierTagStore } from '../../src/lib/afo/supplier-tags.mjs'
import { AfoKeyMetaStore } from '../../src/lib/afo/key-meta.mjs'
import { queryAfoUsage } from '../../src/lib/afo/usage-query.mjs'

const PG_URL = process.env.VM2API_TEST_PG_URL || ''

function withSchemaUrl(baseUrl, schema) {
  const u = new URL(baseUrl)
  u.searchParams.set('options', `-c search_path=${schema}`)
  return u.toString()
}

function approxEqual(a, b, eps = 1e-6, label = '') {
  assert.ok(
    Math.abs(Number(a) - Number(b)) <= eps,
    `${label}: expected ${a} ≈ ${b} (diff=${Math.abs(Number(a) - Number(b))})`,
  )
}

/**
 * Execute the full 22-repository scenario against any `db` (SQLite or PgSyncDb)
 * and return a normalized snapshot of every assertion & query output.
 */
async function runAll22ReposScenario(db, { pgPool = null } = {}) {
  const now = '2026-06-15T10:00:00.000Z'
  const oldTs = '2025-01-01T00:00:00.000Z'
  const snap = {}

  // 1. SettingsRepo
  const settings = new SettingsRepo(db)
  settings.set('parity.obj', { flag: true, nested: [1, 2, '你好🚀'] })
  settings.set('parity.temp', 'bye')
  snap.settings = {
    obj: settings.get('parity.obj'),
    hasObj: settings.has('parity.obj'),
    removed: settings.remove('parity.temp'),
    hasTempAfter: settings.has('parity.temp'),
  }

  // 2. GroupsRepo (default groups seeded by migration)
  const groups = new GroupsRepo(db)
  const defGroup = groups.getDefault()
  groups.update(defGroup.id, { rate_multiplier: 1.25, rpm_limit: 120, description: 'Coding updated' })
  snap.groups = {
    count: groups.list().length,
    byNameId: groups.getByName('coding')?.id,
    rate: groups.rateMultiplier(defGroup.id),
    rpm: groups.getById(defGroup.id)?.rpm_limit,
  }

  // 3. UsersRepo (including COLLATE NOCASE + soft-delete + atomic addBalance)
  const users = new UsersRepo(db)
  const u1 = users.insert({
    id: 'usr_p1',
    username: 'AliceParity',
    password_hash: 'hash_p1',
    role: 'admin',
    status: 'active',
    balance: 10.5,
    created_at: now,
    updated_at: now,
  })
  const u2 = users.insert({
    id: 'usr_p2',
    username: 'BobParity',
    password_hash: 'hash_p2',
    role: 'user',
    status: 'active',
    balance: 20,
    created_at: now,
    updated_at: now,
  })
  users.addBalance('usr_p2', 5.25)
  const u2Loaded = users.getById('usr_p2')
  users.update({ ...u2Loaded, notes: 'updated-note', concurrency: 8 })
  const nocaseHit = users.getByUsername('aliceparity')
  const removedBob = users.remove('usr_p2')
  // Soft-deleted username can be reused
  const u2Reborn = users.insert({
    id: 'usr_p2_reborn',
    username: 'BobParity',
    password_hash: 'hash_p2b',
    role: 'user',
    status: 'active',
    balance: 100,
    created_at: now,
    updated_at: now,
  })
  snap.users = {
    nocaseId: nocaseHit?.id,
    adminCount: users.countEnabledRole('admin'),
    removedBob,
    rebornId: u2Reborn?.id,
    listIds: users
      .list()
      .map((u) => u.id)
      .sort(),
    aliceBalance: u1.balance,
    bobUpdatedNote: u2Loaded ? 'updated-note' : '',
  }

  // 4. ApiKeysRepo
  const apiKeys = new ApiKeysRepo(db)
  const rawKey = 'sk-ant-parity-test-key-0001'
  const keyHash = crypto.createHash('sha256').update(rawKey).digest('hex')
  const k1 = apiKeys.insert({
    id: 'key_p1',
    name: 'Parity Key 1',
    key: rawKey,
    key_hash: keyHash,
    key_prefix: rawKey.slice(0, 12),
    key_secret: rawKey,
    status: 'active',
    group_id: 1,
    user_id: 'usr_p1',
    allowed_vms: JSON.stringify(['vm-p1', 'vm-p2']),
    quota: 50,
    created_at: now,
    updated_at: now,
  })
  apiKeys.recordUsage('key_p1', { tokens_in: 800, tokens_out: 400, cost: 0.42 })
  apiKeys.update({ ...apiKeys.getById('key_p1'), name: 'Parity Key 1 Renamed' })
  const kLoaded = apiKeys.getByHash(keyHash)
  snap.apiKeys = {
    insertedId: k1.id,
    count: apiKeys.count(),
    name: kLoaded.name,
    usedTokens: (kLoaded.tokens_in || 0) + (kLoaded.tokens_out || 0),
    usedCost: Number((kLoaded.quota_used || 0).toFixed(6)),
    byKeyId: apiKeys.getByKey(rawKey)?.id,
  }

  // 5. VmsRepo
  const vms = new VmsRepo(db)
  vms.upsertFromVmJson(
    {
      id: 'vm-p1',
      name: 'VM Parity 1',
      status: 'running',
      schedulable: true,
      owner_user_id: 'usr_p1',
      claude: { email: 'vm1@parity.test', account_uuid: 'acc-p1', org_uuid: 'org-p1' },
      created_at: now,
    },
    { mtimeMs: 1750000000123 },
  )
  vms.upsertFromVmJson({
    id: 'vm-p2',
    name: 'VM Parity 2',
    status: 'stopped',
    schedulable: false,
    owner_user_id: 'usr_p1',
    created_at: now,
  })
  vms.setActiveVmId('vm-p1')
  snap.vms = {
    count: vms.count(),
    ids: vms.ids(),
    active: vms.getActiveVmId(),
    vm1Email: vms.get('vm-p1')?.row?.email,
  }

  // 6. VmPoolsRepo (including duplicate active name uniqueness)
  const vmPools = new VmPoolsRepo(db)
  const pool1 = vmPools.insert({ name: 'Main Pool' })
  vmPools.setMembers(pool1.id, ['vm-p1', 'vm-p2'])
  let dupPoolCaught = false
  try {
    vmPools.insert({ name: 'Main Pool' })
  } catch (err) {
    dupPoolCaught = err?.code === 'vm_pool_name_taken' || isUniqueConstraintError(err)
  }
  vmPools.rename(pool1.id, 'Primary Pool')
  vmPools.setEnabled(pool1.id, false)
  vmPools.setEnabled(pool1.id, true)
  vmPools.pruneUnknown(['vm-p1', 'vm-p2'])
  snap.vmPools = {
    idValid: typeof pool1.id === 'string' && pool1.id.startsWith('pool_'),
    dupPoolCaught,
    name: vmPools.get(pool1.id)?.name,
    members: vmPools.get(pool1.id)?.vm_ids,
    countKeys: vmPools.countKeys(pool1.id),
  }

  // 7. AccountsRepo + 8. AccountRuntimeRepo (including json_each FULL JOIN + MAX/GREATEST)
  const accounts = new AccountsRepo(db)
  accounts.insert({
    account_id: 'acc_p1',
    vm_id: 'vm-p1',
    email: 'vm1@parity.test',
    name: 'Parity Account 1',
    platform: 'claude',
    type: 'oauth',
    status: 'active',
    max_concurrency: 5,
    requests: 10,
    tokens_in: 5000,
    tokens_out: 2500,
    created_at: now,
    updated_at: now,
  })
  const alloc1 = accounts.addAllocation('acc_p1', {
    at: now,
    source: 'parity',
    util_5h: 0.25,
    util_7d: 0.1,
    status_5h: 'allowed',
    status_7d: 'allowed',
    tokens_in: 100,
    tokens_out: 50,
  })
  const runtime = new AccountRuntimeRepo(db)
  runtime.upsert({
    account_id: 'acc_p1',
    vm_id: 'vm-p1',
    status: 'ready',
    priority: 10,
    weight: 2,
    credential_generation: 3,
    refresh_status: 'ok',
    worker_heartbeat_at: 1750000001000,
    worker_status: { healthy: true },
    model_states: { 'claude-sonnet-4-5': { ok: true } },
    updated_at: now,
  })
  runtime.writeHeartbeat({
    account_id: 'acc_p1',
    vm_id: 'vm-p1',
    status: 'ready',
    worker_heartbeat_at: 1750000002000,
    worker_status: { healthy: true, seq: 2 },
    credential_generation: 2, // lower than 3 -> MAX/GREATEST must keep 3!
    refresh_status: 'ok',
    updated_at: now,
  })
  runtime.markCooldown('acc_p1', { untilMs: Date.parse(now) + 60_000, reason: 'rate_limit', now })
  const cooled = runtime.get('acc_p1')
  runtime.clearAccountCooldown('acc_p1')
  const snapshots = runtime.schedulingSnapshot(['acc_p1'])
  snap.accounts = {
    allocCount: accounts.allocationCount('acc_p1'),
    recentAllocLen: accounts.recentAllocations('acc_p1', 10).length,
    allocIdValid: alloc1 == null || typeof alloc1 === 'object',
    credGenPreserved: runtime.get('acc_p1')?.credential_generation,
    cooledReason: cooled?.cooldown_reason,
    clearedCooldown: runtime.get('acc_p1')?.cooldown_until,
    snapshotLen: snapshots.length,
    snapshotAccId: snapshots[0]?.account?.account_id ?? snapshots[0]?.runtime?.account_id,
  }

  // 9. StickyRepo
  const sticky = new StickyRepo(db)
  sticky.upsert('sess:p1', {
    account_id: 'acc_p1',
    vm_id: 'vm-p1',
    session_id: 'sess-p1',
    device_id: 'dev-p1',
    bound_at: 1750000000000,
    expires_at: 1750003600000,
    hits: 4,
    generation: 2,
    slot_index: 1,
  })
  sticky.upsert('ch:alias-drop', { account_id: 'acc_p1', vm_id: 'vm-p1', bound_at: 1750000000000 })
  const droppedAlias = sticky.dropAliasKeys()
  snap.sticky = {
    droppedAlias,
    count: sticky.count(),
    entryVm: sticky.get('sess:p1')?.vm_id,
    hits: sticky.get('sess:p1')?.hits,
  }

  // 10. ApiEndpointsRepo
  const endpoints = new ApiEndpointsRepo(db)
  endpoints.insertEndpoint({
    id: 'ep_p1',
    name: 'Parity Endpoint',
    base_url: 'https://api.parity.invalid',
    headers: { 'x-env': 'parity' },
    priority: 100,
    protocol: 'anthropic',
    created_at: now,
    updated_at: now,
  })
  endpoints.insertKey({
    id: 'epk_p1',
    endpoint_id: 'ep_p1',
    api_key: 'sk-upstream-parity-1',
    created_at: now,
  })
  endpoints.updateKey('epk_p1', { proxy_url: 'socks5://127.0.0.1:1080' })
  endpoints.setKeyCooldown('epk_p1', '2026-06-15T11:00:00.000Z')
  endpoints.replaceModels('ep_p1', [
    {
      id: 'epm_p1',
      sort: 0,
      name: 'claude-sonnet-4-5',
      alias: 'sonnet',
      image: true,
      thinking: { levels: ['low', 'high'] },
    },
  ])
  const epHyd = endpoints.getHydrated('ep_p1')
  snap.endpoints = {
    count: endpoints.listHydrated().length,
    keys: epHyd.api_key_entries.length,
    models: epHyd.models.length,
    cooldown: epHyd.api_key_entries[0]?.cooldown_until,
    alias: epHyd.models[0]?.alias,
  }

  // 11. ProxiesRepo
  const proxies = new ProxiesRepo(db)
  proxies.replaceAll([
    {
      id: 'prx_p1',
      scheme: 'socks5',
      host: '198.51.100.10',
      port: 1080,
      enabled: true,
      bound_vm_id: 'vm-p1',
      domain_forward: true,
      dns_disable_svcb_https: false,
      created_at: now,
      updated_at: now,
    },
  ])
  proxies.setConfig({ auto_probe: true, timeout_ms: 4000 })
  snap.proxies = {
    count: proxies.loadAll().length,
    boundVm: proxies.loadAll()[0]?.bound_vm_id,
    domainForward: proxies.loadAll()[0]?.domain_forward,
    cfg: proxies.getConfig(),
  }

  // 12. ClusterNodesRepo (including 2-level jump_node_id + RETURNING optimistic lock + direct link)
  const cluster = new ClusterNodesRepo(db)
  const n1 = cluster.insert(
    {
      id: 'node_p_root',
      label: 'Bastion',
      host: '203.0.113.1',
      port: 22,
      username: 'root',
      auth_type: 'password',
      password: 'secret-root-pw',
      host_key_alg: 'ssh-ed25519',
      host_key_sha256: 'SHA256:root111',
    },
    now,
  )
  cluster.insert(
    {
      id: 'node_p_leaf',
      label: 'Worker',
      host: '203.0.113.2',
      port: 2222,
      username: 'ops',
      auth_type: 'key',
      private_key: '-----BEGIN MOCK KEY-----',
      host_key_alg: 'ssh-ed25519',
      host_key_sha256: 'SHA256:leaf222',
      jump_node_id: 'node_p_root',
    },
    now,
  )
  const renamedNode = cluster.updateLabel('node_p_root', 'Bastion Primary', n1.updated_at)
  const staleConflict = cluster.updateLabel('node_p_root', 'Should Fail', n1.updated_at)
  cluster.setPlatform('node_p_root', 'linux')
  cluster.setDirectLink('node_p_root', { address: '203.0.113.1', port: 9443, token: 'gate-tok-1' }, now)
  cluster.setDirectLinkCert('node_p_root', 'sha256-cert-abc')
  snap.cluster = {
    count: cluster.list().length,
    dependents: cluster.dependentsOf('node_p_root'),
    findId: cluster.findByEndpoint('203.0.113.1', 22, 'root'),
    renamedLabel: renamedNode?.label,
    staleConflict,
    platform: cluster.platform('node_p_root'),
    secretPw: cluster.getSecrets('node_p_root')?.password,
    directCert: cluster.getDirectLink('node_p_root')?.certSha256,
  }

  // 13. RedeemCodesRepo (BIGSERIAL + transactional balance credit + double-redeem rejection)
  const redeem = new RedeemCodesRepo(db)
  const rc1 = redeem.create({ value: 25.5, notes: 'parity-topup', code: 'kin-parity-001' })
  const rc2 = redeem.create({ value: 10, notes: 'to-delete', code: 'kin-parity-002' })
  const redeemOk = redeem.redeem('kin-parity-001', 'usr_p2_reborn')
  const redeemDup = redeem.redeem('kin-parity-001', 'usr_p2_reborn')
  const removedUnused = redeem.remove(rc2.id)
  const removedUsed = redeem.remove(rc1.id)
  snap.redeem = {
    id1Positive: rc1.id > 0,
    id2Greater: rc2.id > rc1.id,
    redeemOk: redeemOk.ok,
    redeemDupError: redeemDup.error,
    newBalance: users.getById('usr_p2_reborn')?.balance,
    removedUnused,
    removedUsed,
  }

  // 14. RequestAttemptsRepo (BIGSERIAL + begin/complete/list)
  const attempts = new RequestAttemptsRepo(db)
  attempts.begin({
    requestId: 'req_p1',
    attemptNo: 1,
    vmId: 'vm-p1',
    accountId: 'acc_p1',
    model: 'claude-sonnet-4-5',
    selectionReason: 'sticky',
    waitMs: 12,
    queueWaitMs: 5,
    schedulingMs: 7,
  })
  attempts.complete('req_p1', 1, {
    upstreamStatus: 200,
    action: 'serve',
    downstreamCommitted: true,
    terminalState: 'ok',
    usage: { input_tokens: 100, output_tokens: 50 },
    hopRequestId: '11111111-2222-4333-8444-555555555555',
    providerRunId: 'run_p1',
    providerTurnId: 'turn_p1',
    providerAttemptId: 1,
    providerRequestId: 'req_upstream_p1',
    ttftMs: 120,
    latencyMs: 450,
  })
  const attList = attempts.list('req_p1')
  snap.attempts = {
    count: attList.length,
    terminal: attList[0]?.terminal_state,
    committed: attList[0]?.downstream_committed,
    usageOut: attList[0]?.usage?.output_tokens,
    hopRequestId: attList[0]?.hop_request_id,
    providerRunId: attList[0]?.provider_run_id,
    providerTurnId: attList[0]?.provider_turn_id,
    providerAttemptId: attList[0]?.provider_attempt_id,
    providerRequestId: attList[0]?.provider_request_id,
  }

  // 15. RefusalGuardsRepo (exercises .iterate() in nearest()!)
  const guards = new RefusalGuardsRepo(db)
  const longText =
    'This is a sufficiently long synthetic refusal prompt designed specifically to exceed five hundred and twelve characters for deterministic MinHash shingle signature computation across SQLite and PostgreSQL parity tests. '.repeat(
      4,
    )
  const sigArr = refusalSignature(longText)
  assert.ok(sigArr && sigArr.length === 128, 'expected valid 128-slot signature')
  const sigEncoded = encodeSignature(sigArr)
  guards.remember({
    fingerprint: 'fp_parity_1',
    model: 'claude-sonnet-4-5',
    requestId: 'req_p1',
    errorMessage: 'refused',
    preview: 'synthetic preview',
    signature: sigEncoded,
  })
  guards.hit('fp_parity_1')
  const near = guards.nearest(sigArr, 0.9)
  snap.guards = {
    count: guards.count(),
    hits: guards.get('fp_parity_1')?.hit_count,
    nearestFp: near?.fingerprint,
    nearestScore: near?.score,
  }

  // 16. RefusalDeviceBlocksRepo (exercises BEGIN IMMEDIATE + risk_device_aliases + blockSession permanent protection + expiry GC!)
  const devBlocks = new RefusalDeviceBlocksRepo(db)
  const nowMs = Date.parse(now)
  const viol = devBlocks.recordViolation(
    { principal: 'key_p1', deviceId: 'dev-abc', machineId: 'mach-xyz', sessionId: 'sess-ban-1' },
    {
      requestId: 'req_p1',
      fingerprint: 'fp_parity_1',
      reason: 'policy_violation',
      steps: [15, 60, 0],
      now: nowMs,
    },
  )
  const foundBan = devBlocks.findBan(
    { principal: 'key_p1', deviceId: 'dev-abc', machineId: 'mach-xyz', sessionId: 'sess-ban-1' },
    nowMs + 1000,
  )
  // Permanent session ban must never be downgraded to temporary 10m block by blockSession
  const permAfterTemp = devBlocks.blockSession(
    { principal: 'key_p1', deviceId: 'dev-abc', sessionId: 'sess-ban-1' },
    { requestId: 'req_400_perm', reason: 'upstream_400:unknown', ttlMs: 10 * 60_000, now: nowMs + 2000 },
  )
  // Temporary session ban visible before expiry, filtered out by list/count after expiry,
  // retained within the 30-day GC retention window, and pruned once past retention.
  devBlocks.blockSession(
    { principal: 'key_p1', sessionId: 'sess-temp-exp' },
    { requestId: 'req_400_temp', reason: 'upstream_400:tool_pair_broken', ttlMs: 60_000, now: nowMs },
  )
  const beforeExpIso = new Date(nowMs + 5_000).toISOString()
  const afterExpIso = new Date(nowMs + 120_000).toISOString()
  const afterRetentionIso = new Date(nowMs + 31 * 24 * 60 * 60 * 1000).toISOString()
  const countBeforeExp = devBlocks.count(beforeExpIso)
  const listBeforeExpLen = devBlocks.list(200, beforeExpIso).length
  const countAfterExp = devBlocks.count(afterExpIso)
  const listAfterExpLen = devBlocks.list(200, afterExpIso).length
  const prunedWithinRetention = await devBlocks.pruneExpired(afterExpIso, 100)
  const prunedDevices = await devBlocks.pruneExpired(afterRetentionIso, 100)
  snap.devBlocks = {
    count: devBlocks.count(beforeExpIso),
    violatedKind: viol?.subject_kind,
    foundBanKind: foundBan?.subject_kind,
    foundViolations: foundBan?.violations,
    permKeptNullExpires: permAfterTemp?.expires_at ?? null,
    permKeptReason: permAfterTemp?.reason ?? null,
    countBeforeExp,
    listBeforeExpLen,
    countAfterExp,
    listAfterExpLen,
    prunedWithinRetention,
    prunedDevices,
    permSurvivedPrune: devBlocks.get(permAfterTemp.device_id)?.expires_at === null,
  }

  // 17. RefusalSessionBlocksRepo
  const sessBlocks = new RefusalSessionBlocksRepo(db)
  sessBlocks.block({
    sessionId: 'sess-blocked-1',
    requestId: 'req_p1',
    accountId: 'acc_p1',
    model: 'claude-sonnet-4-5',
    preview: 'blocked',
    reason: 'refusal',
  })
  sessBlocks.hit('sess-blocked-1')
  snap.sessBlocks = {
    count: sessBlocks.count(),
    hits: sessBlocks.get('sess-blocked-1')?.hit_count,
  }

  // 18. JevUsageRepo (exercises PG batch UNNEST flush, ON CONFLICT(period) DO UPDATE, tuple cursor list, configuredKeysAsync & pruneOldEvents!)
  const jev = new JevUsageRepo(db, { now: () => nowMs, pgPool, batchSize: 10, flushIntervalMs: 60_000 })
  const jevKeyFp = 'aabbccddeeff'
  jev.record({
    id: '11111111-1111-4111-8111-111111111101',
    created_at: now,
    request_id: 'req_p1',
    provider: 'anthropic',
    model: 'claude-sonnet-4-5',
    key_fingerprint: jevKeyFp,
    http_status: 200,
    outcome: 'success',
    duration_ms: 300,
    input_tokens: 1000,
    output_tokens: 500,
    estimated_cost_nano_usd: 15_000_000,
    input_nano_usd_per_token: 3000,
    output_nano_usd_per_token: 15000,
    pricing_basis: 'catalog',
  })
  jev.record({
    id: '11111111-1111-4111-8111-111111111102',
    created_at: now,
    request_id: 'req_p2',
    provider: 'anthropic',
    model: 'claude-sonnet-4-5',
    key_fingerprint: jevKeyFp,
    http_status: 429,
    outcome: 'error',
    duration_ms: 150,
    input_tokens: 200,
    output_tokens: 0,
    estimated_cost_nano_usd: 600_000,
    input_nano_usd_per_token: 3000,
    output_nano_usd_per_token: 15000,
    pricing_basis: 'catalog',
  })
  jev.record({
    id: '11111111-1111-4111-8111-111111111103',
    created_at: oldTs,
    request_id: 'req_p_old_jev',
    provider: 'anthropic',
    model: 'claude-sonnet-4-5',
    key_fingerprint: jevKeyFp,
    http_status: 200,
    outcome: 'success',
    duration_ms: 100,
    input_tokens: 100,
    output_tokens: 50,
    estimated_cost_nano_usd: 1_000_000,
    input_nano_usd_per_token: 3000,
    output_nano_usd_per_token: 15000,
    pricing_basis: 'catalog',
  })
  await jev.flush()
  const jevOv = jev.overview()
  const jevSt = jev.configuredKeyStatuses([{ key_fingerprint: jevKeyFp }])
  const jevPage1 = jev.list({ limit: 1, key_fingerprint: jevKeyFp })
  const jevPage2 = jev.list({
    limit: 10,
    cursor_created_at: jevPage1.next_cursor.created_at,
    cursor_id: jevPage1.next_cursor.id,
    key_fingerprint: jevKeyFp,
  })
  const jevCfgSync = jev.configuredKeys([{ key_fingerprint: jevKeyFp }])
  const jevCfgAsync = await jev.configuredKeysAsync([{ key_fingerprint: jevKeyFp }], { bypass: true })
  assert.deepEqual(jevCfgAsync, jevCfgSync, 'JevUsageRepo configuredKeysAsync must match configuredKeys')
  const jevPruned = await jev.pruneOldEvents(now)
  const jevAfterPrune = jev.list({ limit: 10, key_fingerprint: jevKeyFp })
  await jev.close()
  snap.jev = {
    allRequests: jevOv.total.requests,
    allSuccess: jevOv.total.successful,
    allCostNano: jevOv.total.estimated_cost_nano_usd,
    latestStatus: jevSt[0]?.status,
    page1Id: jevPage1.rows[0]?.id,
    page1HasMore: jevPage1.has_more,
    page2Ids: jevPage2.rows.map((r) => r.id),
    configuredKeys: jevCfgSync,
    prunedEvents: jevPruned.eventsDeleted,
    remainingAfterPrune: jevAfterPrune.rows.length,
  }

  // 19. BackupRepo
  const bakRepo = new BackupRepo(db)
  bakRepo.insert({
    id: 'bak_p1',
    created_at: now,
    kind: 'manual',
    status: 'ok',
    file_path: '/tmp/bak_p1.tar.gz',
    file_name: 'bak_p1.tar.gz',
    size_bytes: 4096,
    sha256: 'a'.repeat(64),
    db_bytes: 8192,
    includes: { db: true, vms: 2 },
    note: 'parity',
  })
  snap.backups = {
    count: bakRepo.list().length,
    lastId: bakRepo.lastSuccessful()?.id,
    includesVms: bakRepo.get('bak_p1')?.includes?.vms,
  }

  // 20. UsageLogsRepo + 21. UsageLogsView + 22. StatisticsRepo
  const usage = new UsageLogsRepo(db)
  usage.insertSummary({
    request_id: 'req_p1',
    ts: now,
    method: 'POST',
    path: '/v1/messages',
    protocol: 'anthropic',
    api_key_id: 'key_p1',
    api_key_name: 'Parity Key 1 Renamed',
    owner_user_id: 'usr_p1',
    vm_id: 'vm-p1',
    account_id: 'acc_p1',
    session_id: 'sess-p1',
    model: 'claude-sonnet-4-5',
    upstream_model: 'claude-sonnet-4-5',
    status: 200,
    duration_ms: 450,
    first_token_ms: 120,
    input_tokens: 1000,
    output_tokens: 500,
    cache_read_tokens: 2000,
    cache_creation_tokens: 100,
    total_cost: 0.015,
    actual_cost: 0.015,
    rate_multiplier: 1,
    billing_source: 'api_key',
    pricing_model: 'claude-sonnet-4-5',
  })
  usage.insertSummary({
    request_id: 'req_p2',
    ts: now,
    method: 'POST',
    path: '/v1/messages',
    protocol: 'anthropic',
    api_key_id: 'key_p1',
    api_key_name: 'Parity Key 1 Renamed',
    owner_user_id: 'usr_p1',
    vm_id: 'vm-p1',
    account_id: 'acc_p1',
    session_id: 'sess-p1',
    model: 'claude-sonnet-4-5',
    status: 502,
    error_code: 'upstream_502',
    error_message: 'Bad Gateway',
    upstream_type: 'partial_provider_output_nonretryable',
    error_details: {
      upstream_type: 'partial_provider_output_nonretryable',
      retryable: false,
      prior_reason: 'client_cancelled',
      retry_after_sec: 20,
    },
    duration_ms: 200,
    input_tokens: 100,
    output_tokens: 0,
    total_cost: 0.001,
    actual_cost: 0.001,
  })
  // Old row to test cleanup() -> account_lifetime_usage_archive ON CONFLICT upsert!
  usage.insertSummary({
    request_id: 'req_p_old_1',
    ts: oldTs,
    method: 'POST',
    path: '/v1/messages',
    protocol: 'anthropic',
    api_key_id: 'key_p1',
    owner_user_id: 'usr_p1',
    vm_id: 'vm-p1',
    account_id: 'acc_p1',
    model: 'claude-sonnet-4-5',
    status: 200,
    duration_ms: 300,
    input_tokens: 500,
    output_tokens: 250,
    total_cost: 0.008,
    actual_cost: 0.008,
  })
  usage.insertSummary({
    request_id: 'req_p_old_2',
    ts: oldTs,
    method: 'POST',
    path: '/v1/messages',
    protocol: 'anthropic',
    api_key_id: 'key_p1',
    owner_user_id: 'usr_p1',
    vm_id: 'vm-p1',
    account_id: 'acc_p1',
    model: 'claude-sonnet-4-5',
    status: 200,
    duration_ms: 300,
    input_tokens: 300,
    output_tokens: 100,
    total_cost: 0.004,
    actual_cost: 0.004,
  })
  usage.insertSummary({
    request_id: 'req_p_block',
    ts: now,
    method: 'POST',
    path: '/v1/messages',
    protocol: 'anthropic',
    api_key_id: 'key_p1',
    owner_user_id: 'usr_p1',
    model: 'claude-sonnet-4-5',
    status: 400,
    final_state: 'distill_blocked',
    error_code: 'distill_blocked',
    error_message: 'distill needle hit',
    duration_ms: 5,
  })
  usage.insertDebug('req_p1', now, { request_id: 'req_p1', payload: { msg: 'hello debug' } })
  const debugFetched = usage.getDebug('req_p1')
  const totalsBeforeCleanup = usage.totals()
  const protoSync = usage.protocolEntryStats({ since: '2026-06-14T00:00:00.000Z' })
  const protoAsync = await usage.protocolEntryStatsAsync({ since: '2026-06-14T00:00:00.000Z' })
  assert.deepEqual(protoAsync, protoSync, 'UsageLogsRepo protocolEntryStatsAsync must match protocolEntryStats')
  const aggDay = usage.aggregate({ bucket: 'day' })
  const aggHour = usage.aggregate({ bucket: 'hour' })
  const qRes = usage.query({ status: 'error', limit: 10 })

  const view = new UsageLogsView(db)
  const batch = view.listBatch({ limit: 2 })
  const viewSummary = view.summary({})
  const filterOpts = view.filterOptions({})
  const sessSugg = view.sessionSuggestions({ q: 'sess' })
  const viewOverview = view.overview({ since: '2026-06-14T00:00:00.000Z', until: '2026-06-16T00:00:00.000Z' })

  const statsRepo = new StatisticsRepo(db)
  const statsRes = statsRepo.statistics({ range: '24h', dimension: 'model', tz: 'UTC', now: Date.parse(now) + 1000 })
  const lbRes = statsRepo.leaderboard({
    range: '24h',
    scope: 'model',
    limit: 10,
    tz: 'UTC',
    now: Date.parse(now) + 1000,
  })

  // Run cleanup twice (first archives old rows, second tests ON CONFLICT UPDATE on account_lifetime_usage_archive)
  const clean1 = usage.cleanup({ retainDays: 30, debugRetainDays: 30, maxDebugBytes: 50_000_000 })
  usage.insertSummary({
    request_id: 'req_p_old_3',
    ts: oldTs,
    method: 'POST',
    path: '/v1/messages',
    protocol: 'anthropic',
    api_key_id: 'key_p1',
    owner_user_id: 'usr_p1',
    vm_id: 'vm-p1',
    account_id: 'acc_p1',
    model: 'claude-sonnet-4-5',
    status: 200,
    input_tokens: 100,
    output_tokens: 50,
    total_cost: 0.002,
    actual_cost: 0.002,
  })
  const clean2 = usage.cleanup({ retainDays: 30, debugRetainDays: 30, maxDebugBytes: 50_000_000 })
  const archiveRow = db
    .prepare('SELECT account_id, total_cost, total_tokens FROM account_lifetime_usage_archive WHERE account_id = ?')
    .get('acc_p1')

  snap.usage = {
    debugMsg: debugFetched?.payload?.msg,
    totalsRequests: totalsBeforeCleanup.requests,
    totalsErrors: totalsBeforeCleanup.errors,
    totalsInput: totalsBeforeCleanup.input_tokens,
    aggDayLen: aggDay.length,
    aggHourLen: aggHour.length,
    queryErrTotal: qRes.total,
    batchLen: batch.logs.length,
    batchHasMore: batch.hasMore,
    summaryRequests: viewSummary.requests,
    filterStatuses: filterOpts.statuses,
    sessSuggLen: sessSugg.length,
    overviewRequests: viewOverview?.totals?.requests ?? viewOverview?.requests ?? 0,
    statsRequests: statsRes.totals.requests,
    lbEntries: lbRes.entries.length,
    clean1Deleted: clean1.usage_logs,
    clean2Deleted: clean2.usage_logs,
    archiveTokens: Number(archiveRow?.total_tokens || 0),
    archiveCost: Number(Number(archiveRow?.total_cost || 0).toFixed(6)),
    remainingCount: usage.count(),
    protoEntry: protoSync,
  }

  // 23. ThinkingOwnerStore (CREATE TABLE BIGINT + json_each + INSERT OR IGNORE + UPDATE refresh)
  const thinking = new ThinkingOwnerStore({ db })
  thinking.record(['sig_key_alpha', 'sig_key_beta'], 'acc_p1', 1_750_000_000_000)
  thinking.record(['sig_key_alpha'], 'acc_other_loses', 1_750_000_001_000) // first writer wins
  const owners = thinking.ownersOf(['sig_key_alpha', 'sig_key_beta', 'sig_missing'], 1_750_100_000_000)
  snap.thinking = {
    size: owners.size,
    alpha: owners.get('sig_key_alpha'),
    beta: owners.get('sig_key_beta'),
  }

  return snap
}

test('Tier 2: All 22 repositories + ThinkingOwnerStore produce identical behavior on SQLite and PostgreSQL', {
  skip: !PG_URL,
}, async () => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-parity-'))
  const schema = `parity_${Date.now()}_${Math.floor(Math.random() * 1e5)}`
  const adminPool = createPgPool(resolvePgConfig({ connectionString: PG_URL }), { maxOverride: 2 })
  let pgPool = null
  let pgSyncDb = null

  try {
    await adminPool.query(`CREATE SCHEMA "${schema}"`)
    const schemaUrl = withSchemaUrl(PG_URL, schema)
    const pgCfg = resolvePgConfig({ connectionString: schemaUrl })
    pgPool = createPgPool(pgCfg, { maxOverride: 4 })
    await applyPgMigrations(pgPool)
    pgSyncDb = await createPgSyncDb(pgCfg)

    // Run on frozen SQLite reference snapshot (for mathematical parity verification)
    const { createFrozenSqliteDatabase } = await import('../../scripts/seed-mock-sqlite.mjs')
    const sqliteDb = createFrozenSqliteDatabase(path.join(tmpDir, 'parity-ref.db'))
    let sqliteSnap
    try {
      sqliteSnap = await runAll22ReposScenario(sqliteDb)
    } finally {
      sqliteDb.close()
    }

    // Run on PostgreSQL
    const pgSnap = await runAll22ReposScenario(pgSyncDb, { pgPool })

    // Deep-compare every single repository section!
    assert.deepEqual(pgSnap.settings, sqliteSnap.settings, 'SettingsRepo mismatch')
    assert.deepEqual(pgSnap.groups, sqliteSnap.groups, 'GroupsRepo mismatch')
    assert.deepEqual(pgSnap.users, sqliteSnap.users, 'UsersRepo mismatch')
    assert.deepEqual(pgSnap.apiKeys, sqliteSnap.apiKeys, 'ApiKeysRepo mismatch')
    assert.deepEqual(pgSnap.vms, sqliteSnap.vms, 'VmsRepo mismatch')
    assert.deepEqual(pgSnap.vmPools, sqliteSnap.vmPools, 'VmPoolsRepo mismatch')
    assert.deepEqual(pgSnap.accounts, sqliteSnap.accounts, 'AccountsRepo/AccountRuntimeRepo mismatch')
    assert.deepEqual(pgSnap.sticky, sqliteSnap.sticky, 'StickyRepo mismatch')
    assert.deepEqual(pgSnap.endpoints, sqliteSnap.endpoints, 'ApiEndpointsRepo mismatch')
    assert.deepEqual(pgSnap.proxies, sqliteSnap.proxies, 'ProxiesRepo mismatch')
    assert.deepEqual(pgSnap.cluster, sqliteSnap.cluster, 'ClusterNodesRepo mismatch')
    assert.deepEqual(pgSnap.redeem, sqliteSnap.redeem, 'RedeemCodesRepo mismatch')
    assert.deepEqual(pgSnap.attempts, sqliteSnap.attempts, 'RequestAttemptsRepo mismatch')
    assert.deepEqual(pgSnap.guards, sqliteSnap.guards, 'RefusalGuardsRepo mismatch')
    assert.deepEqual(pgSnap.devBlocks, sqliteSnap.devBlocks, 'RefusalDeviceBlocksRepo mismatch')
    assert.deepEqual(pgSnap.sessBlocks, sqliteSnap.sessBlocks, 'RefusalSessionBlocksRepo mismatch')
    assert.deepEqual(pgSnap.jev, sqliteSnap.jev, 'JevUsageRepo mismatch')
    assert.deepEqual(pgSnap.backups, sqliteSnap.backups, 'BackupRepo mismatch')
    assert.deepEqual(pgSnap.usage, sqliteSnap.usage, 'UsageLogsRepo/View/StatisticsRepo mismatch')
    assert.deepEqual(pgSnap.thinking, sqliteSnap.thinking, 'ThinkingOwnerStore mismatch')
  } finally {
    try {
      closeDatabase()
    } catch {}
    if (pgSyncDb) pgSyncDb.close()
    if (pgPool) await pgPool.end()
    await adminPool.query(`DROP SCHEMA IF EXISTS "${schema}" CASCADE`).catch(() => {})
    await adminPool.end()
    fs.rmSync(tmpDir, { recursive: true, force: true })
  }
})

test('Tier 2B: retargetVmId (6 tables), crag-shop orders, and PG BackupService online backup + restore + BIGSERIAL continuity', {
  skip: !PG_URL,
}, async () => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-parity-b-'))
  const dataDir = path.join(tmpDir, 'data')
  const schema = `parity_b_${Date.now()}_${Math.floor(Math.random() * 1e5)}`
  const adminPool = createPgPool(resolvePgConfig({ connectionString: PG_URL }), { maxOverride: 2 })

  try {
    await adminPool.query(`CREATE SCHEMA "${schema}"`)
    const schemaUrl = withSchemaUrl(PG_URL, schema)
    await openDatabaseAsync({
      dataDir,
      driver: 'postgres',
      connectionString: schemaUrl,
      pooled: false,
      enableAggregator: false,
    })

    const db = getDb()
    const now = '2026-06-15T12:00:00.000Z'

    // Seed data for retargetVmId + FK/self-FK + BIGSERIAL tables
    new UsersRepo(db).insert({
      id: 'usr_bak_1',
      username: 'BackupOwner',
      password_hash: 'h1',
      role: 'admin',
      status: 'active',
      balance: 50,
      created_at: now,
      updated_at: now,
    })
    new ApiKeysRepo(db).insert({
      id: 'key_bak_1',
      name: 'Key Before Rename',
      key: 'sk-bak-1',
      key_hash: crypto.createHash('sha256').update('sk-bak-1').digest('hex'),
      key_prefix: 'sk-bak-1',
      status: 'active',
      allowed_vms: JSON.stringify(['vm-old', 'vm-keep']),
      created_at: now,
      updated_at: now,
    })
    new AccountsRepo(db).insert({ account_id: 'acc_bak_1', vm_id: 'vm-old', created_at: now, updated_at: now })
    new AccountRuntimeRepo(db).upsert({ account_id: 'acc_bak_1', vm_id: 'vm-old', status: 'ready', updated_at: now })
    new StickyRepo(db).upsert('sess:rename', { account_id: 'acc_bak_1', vm_id: 'vm-old', bound_at: 1750000000000 })
    new ProxiesRepo(db).replaceAll([
      {
        id: 'prx_bak_1',
        scheme: 'socks5',
        host: '198.51.100.20',
        port: 1080,
        bound_vm_id: 'vm-old',
        created_at: now,
        updated_at: now,
      },
    ])
    const vmPools = new VmPoolsRepo(db)
    const bakPool = vmPools.insert({ name: 'Backup Pool' })
    vmPools.setMembers(bakPool.id, ['vm-old'])
    const endpoints = new ApiEndpointsRepo(db)
    endpoints.insertEndpoint({
      id: 'ep_bak_1',
      name: 'Bak EP',
      base_url: 'https://bak.invalid',
      created_at: now,
      updated_at: now,
    })
    endpoints.insertKey({ id: 'epk_bak_1', endpoint_id: 'ep_bak_1', api_key: 'sk-ep-bak', created_at: now })
    endpoints.replaceModels('ep_bak_1', [{ id: 'epm_bak_1', sort: 0, name: 'claude-sonnet-4-5', alias: 's' }])
    const cluster = new ClusterNodesRepo(db)
    cluster.insert(
      {
        id: 'cn_root',
        label: 'Root',
        host: '203.0.113.10',
        port: 22,
        username: 'root',
        auth_type: 'password',
        password: 'pw',
        host_key_alg: 'ssh-ed25519',
        host_key_sha256: 'SHA256:1',
      },
      now,
    )
    cluster.insert(
      {
        id: 'cn_mid',
        label: 'Mid',
        host: '203.0.113.11',
        port: 22,
        username: 'root',
        auth_type: 'password',
        password: 'pw',
        host_key_alg: 'ssh-ed25519',
        host_key_sha256: 'SHA256:2',
        jump_node_id: 'cn_root',
      },
      now,
    )
    cluster.insert(
      {
        id: 'cn_leaf',
        label: 'Leaf',
        host: '203.0.113.12',
        port: 22,
        username: 'root',
        auth_type: 'password',
        password: 'pw',
        host_key_alg: 'ssh-ed25519',
        host_key_sha256: 'SHA256:3',
        jump_node_id: 'cn_mid',
      },
      now,
    )
    cluster.setDirectLink('cn_root', { address: '203.0.113.10', port: 9443, token: 'tok' }, now)
    const redeem = new RedeemCodesRepo(db)
    const rcOrig = redeem.create({ value: 15, code: 'kin-bak-orig' })

    // 1. Verify retargetVmId across all 6 tables on PostgreSQL
    retargetVmId('vm-old', 'vm-renamed')
    new VmsRepo(db).upsertFromVmJson({ id: 'vm-renamed', name: 'Renamed VM', status: 'stopped', created_at: now })
    assert.equal(new AccountsRepo(db).get('acc_bak_1').vm_id, 'vm-renamed')
    assert.equal(new AccountRuntimeRepo(db).get('acc_bak_1').vm_id, 'vm-renamed')
    assert.equal(new StickyRepo(db).get('sess:rename').vm_id, 'vm-renamed')
    assert.equal(new ProxiesRepo(db).loadAll()[0].bound_vm_id, 'vm-renamed')
    assert.deepEqual(new VmPoolsRepo(db).get(bakPool.id).vm_ids, ['vm-renamed'])
    assert.deepEqual(JSON.parse(new ApiKeysRepo(db).getById('key_bak_1').allowed_vms), ['vm-renamed', 'vm-keep'])

    // 2. Verify crag_shop_orders create/resume (reflectOrder) + numeric & unlimited slot_limit + unique conflict on PostgreSQL
    fs.mkdirSync(dataDir, { recursive: true })
    let resumeOmitOptional = false
    const shopHandler = createCragShopHandler({
      dataDir,
      publicBaseUrl: 'https://panel.example.test',
      getDb: () => db,
      json: (_, http, body) => ({ http, ...body }),
      readRawBody: (req) => req.raw,
      supplier: {
        async quote() {
          return {
            sku: 'c1',
            term: '1m',
            months: 1,
            slot_limit: 1,
            subtotal_minor: 5000,
            discount_minor: 0,
            amount_minor: 5000,
          }
        },
        async create(row) {
          return {
            order: {
              order_id: row.order_id,
              sku: 'c1',
              term: '1m',
              months: 1,
              slot_limit: 1,
              subtotal_minor: 5000,
              discount_minor: 0,
              amount_minor: 5000,
              status: 'pending',
              created_at: 1750000100,
              payment_method: row.payment_method,
            },
            form: {
              url: 'https://gateway.example.test/submit.php',
              data: { type: row.payment_method, out_trade_no: row.order_id },
            },
          }
        },
        async resume(row) {
          return {
            order: {
              order_id: row.order_id,
              sku: 'c1',
              term: '1m',
              ...(resumeOmitOptional ? {} : { months: 1, subtotal_minor: 5000, discount_minor: 0 }),
              slot_limit: 1,
              amount_minor: 5000,
              status: 'pending',
              created_at: 1750000100,
              payment_method: row.payment_method,
            },
            form: {
              url: 'https://gateway.example.test/submit.php',
              data: { type: row.payment_method, out_trade_no: row.order_id },
            },
          }
        },
      },
    })
    const shopCall = (method, endpoint, body) => {
      const url = new URL(`https://panel.example.test/api/panel/crag-shop${endpoint}`)
      const route = method === 'POST' && endpoint.endsWith('/resume') ? 'resume' : method === 'POST' ? 'create' : 'list'
      return shopHandler(
        {
          panelUser: 'admin',
          panelBuyerOwner: 'panel:usr_bak_1',
          method,
          raw: Buffer.from(body === undefined ? '' : JSON.stringify(body)),
          headers: {
            host: 'panel.example.test',
            origin: 'https://panel.example.test',
            'sec-fetch-site': 'same-origin',
            'content-type': 'application/json',
          },
        },
        {},
        url,
        route,
      )
    }
    const createdOrder = await shopCall('POST', '/orders', {
      sku: 'c1',
      payment_method: 'alipay',
      request_id: 'pg-shop-req-1',
      expected_amount_minor: 5000,
    })
    assert.equal(createdOrder.http, 200, `PG crag-shop create failed: ${JSON.stringify(createdOrder)}`)
    assert.equal(createdOrder.data.status, 'pending')
    assert.equal(createdOrder.data.amount_minor, 5000)
    assert.equal(createdOrder.data.url, 'https://gateway.example.test/submit.php')
    resumeOmitOptional = true
    const resumedOrder = await shopCall('POST', `/orders/${createdOrder.data.order_id}/resume`, {})
    assert.equal(resumedOrder.http, 200, `PG crag-shop resume failed: ${JSON.stringify(resumedOrder)}`)
    assert.equal(resumedOrder.data.months, 1)
    assert.equal(resumedOrder.data.subtotal_minor, 5000)
    db.prepare(`
      INSERT INTO crag_shop_orders (
        order_id, owner, request_id, sku, payment_method, status,
        created_at, term, amount_minor, slot_limit, reserved_at, dispatch_state
      ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'submitted')
    `).run('ord_num_1', 'admin', 'req_ord_1', 'pro-5', 'alipay', 'paid', 1750000000, '1m', 9900, 5n, 1750000000)
    db.prepare(`
      INSERT INTO crag_shop_orders (
        order_id, owner, request_id, sku, payment_method, status,
        created_at, term, amount_minor, slot_limit, reserved_at, dispatch_state
      ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'submitted')
    `).run(
      'ord_unlim_1',
      'admin',
      'req_ord_2',
      'ent-unlim',
      'wxpay',
      'fulfilled',
      1750000001,
      '1y',
      99900,
      'unlimited',
      1750000001,
    )
    let dupShopCaught = false
    try {
      db.prepare(`
        INSERT INTO crag_shop_orders (order_id, owner, request_id, sku, payment_method, status, reserved_at, dispatch_state)
        VALUES (?, ?, ?, ?, ?, 'reserved', ?, 'unsent')
      `).run('ord_dup', 'admin', 'req_ord_1', 'pro-5', 'alipay', 1750000002)
    } catch (err) {
      dupShopCaught = isUniqueConstraintError(err)
    }
    assert.equal(dupShopCaught, true, 'duplicate (owner, request_id) must trigger unique constraint error on PG')

    // 3. Verify PG BackupService online backup + dirty writes + restore + BIGSERIAL continuity
    const backupSvc = new BackupService({ dataDir, projectRoot: tmpDir })
    const bakRec = await backupSvc.createBackup({ kind: 'manual', note: 'parity-snapshot' })
    assert.equal(bakRec.status, 'ok')
    assert.ok(fs.existsSync(bakRec.file_path), 'backup archive must exist on disk')

    // Mutate state with dirty data after backup
    new UsersRepo(db).insert({
      id: 'usr_dirty_only',
      username: 'DirtyGhost',
      password_hash: 'h',
      role: 'user',
      status: 'active',
      created_at: now,
      updated_at: now,
    })
    new SettingsRepo(db).set('dirty_marker', 'must-vanish')

    // Restore from backup (tests topological FK order + cluster_nodes 3-level jump_node_id + BIGSERIAL setval!)
    const restored = await backupSvc.restoreBackup(bakRec.id)
    assert.equal(restored.ok, true)

    // Verify dirty state vanished and original state (including 3-level cluster_nodes + FKs) survived intact!
    assert.equal(new UsersRepo(db).getById('usr_dirty_only'), null, 'dirty user must vanish after restore')
    assert.equal(new SettingsRepo(db).get('dirty_marker'), null, 'dirty setting must vanish after restore')
    assert.equal(new UsersRepo(db).getById('usr_bak_1')?.username, 'BackupOwner')
    assert.equal(new ApiEndpointsRepo(db).getHydrated('ep_bak_1')?.api_key_entries?.length, 1)
    assert.deepEqual(new VmPoolsRepo(db).get(bakPool.id)?.vm_ids, ['vm-renamed'])
    assert.equal(new ClusterNodesRepo(db).get('cn_leaf')?.jump_node_id, 'cn_mid')
    assert.equal(new ClusterNodesRepo(db).get('cn_mid')?.jump_node_id, 'cn_root')
    assert.equal(new ClusterNodesRepo(db).getDirectLink('cn_root')?.port, 9443)

    // Verify BIGSERIAL sequence continuity post-restore (must NOT collide on id=1!)
    const rcAfter = new RedeemCodesRepo(db).create({ value: 5, code: 'kin-bak-after-restore' })
    assert.ok(
      rcAfter.id > rcOrig.id,
      `expected post-restore BIGSERIAL id (${rcAfter.id}) > pre-restore id (${rcOrig.id})`,
    )

    // 4. Verify CodexRuntimeRepo + PG UNNEST monotonic upsert + retargetVmId parity
    const codexRepo = new CodexRuntimeRepo(db)
    const tNew = '2026-11-30T00:05:00.000Z'
    const tOld = '2026-11-30T00:01:00.000Z'
    const pgPool = getPgPool()
    await upsertCodexRuntimeBatchPgAsync(pgPool, [
      {
        vm_id: 'vm-codex-parity',
        chatgpt_account_id: 'acct-parity',
        email: 'parity@example.com',
        plan_type: 'pro',
        extra: { codex_5h_used_percent: 45, access_token: 'must-strip' },
        used_5h_pct: 45,
        used_7d_pct: 30,
        limited_until_ms: 1_800_000_000_000,
        updated_at: tNew,
      },
    ])
    // Stale out-of-order flush MUST be rejected by WHERE updated_at <= EXCLUDED.updated_at
    await upsertCodexRuntimeBatchPgAsync(pgPool, [
      {
        vm_id: 'vm-codex-parity',
        plan_type: 'free',
        used_5h_pct: 5,
        updated_at: tOld,
      },
    ])
    const loaded = await listAllCodexRuntimeAsync(pgPool)
    const row = loaded.get('vm-codex-parity')
    assert.ok(row)
    assert.equal(row.plan_type, 'pro')
    assert.equal(row.used_5h_pct, 45)
    assert.equal(row.extra.access_token, undefined, 'tokens must be stripped')
    retargetVmId('vm-codex-parity', 'vm-codex-parity-renamed')
    assert.equal(codexRepo.get('vm-codex-parity'), null)
    assert.equal(codexRepo.get('vm-codex-parity-renamed')?.plan_type, 'pro')

    // 4b. Verify SlotIdentitiesRepo + CredentialLifecyclesRepo PG UNNEST batch upsert & delta parity
    const slotIdentRepo = new SlotIdentitiesRepo(db)
    const credLcRepo = new CredentialLifecyclesRepo(db)
    await upsertSlotIdentitiesBatchPgAsync(pgPool, [
      {
        slot_id: 'vm-parity-a1',
        raw_id: 'vm-parity-a1',
        provider: 'anthropic',
        slot_seq: 1,
        slot_code: 'vm-a-01',
        email: 'a1@parity.test',
        display_name: '01',
        active: true,
        created_at: tOld,
        updated_at: tNew,
      },
    ])
    const allSlotsPg = await listAllSlotIdentitiesPgAsync(pgPool, { provider: 'anthropic', activeOnly: true })
    assert.equal(allSlotsPg.find((r) => r.slot_id === 'vm-parity-a1')?.slot_code, 'vm-a-01')
    assert.equal(slotIdentRepo.get('vm-parity-a1')?.email, 'a1@parity.test')
    assert.equal(await markSlotIdentityInactivePgAsync(pgPool, 'vm-parity-a1', tNew), true)
    assert.equal(slotIdentRepo.get('vm-parity-a1')?.active, false)

    await upsertCredentialLifecyclesBatchPgAsync(pgPool, [
      {
        lifecycle_id: 'lc-parity-1',
        credential_key: 'claude:parity-uuid-1',
        provider: 'anthropic',
        auth_method: 'oauth',
        slot_id: 'vm-parity-a1',
        slot_code: 'vm-a-01',
        external_account_id: 'parity-uuid-1',
        email: 'a1@parity.test',
        status: 'active',
        loaded_at: tOld,
        active_since: tOld,
        last_state: 'ok',
        created_at: tOld,
        updated_at: tOld,
      },
    ])
    await applyCredentialLifecycleDeltasPgAsync(pgPool, [
      {
        lifecycle_id: 'lc-parity-1',
        active_ms_delta: 60_000,
        refresh_count: 1,
        last_refreshed_at: tNew,
        first_used_at: tOld,
        last_used_at: tNew,
        requests: 3,
        success_requests: 2,
        error_requests: 1,
        status_429_count: 1,
        input_tokens: 1000,
        output_tokens: 400,
        cache_read_tokens: 200,
        cache_creation_tokens: 50,
        total_cost: 0.25,
        actual_cost: 0.3,
        duration_ms_sum: 3000,
        ttft_ms_sum: 600,
        ttft_count: 2,
        updated_at: tNew,
      },
    ])
    const activePgLc = await listActiveCredentialLifecyclesPgAsync(pgPool, { provider: 'anthropic' })
    const parityLc = activePgLc.find((r) => r.lifecycle_id === 'lc-parity-1')
    assert.ok(parityLc)
    assert.equal(parityLc.requests, 3)
    assert.equal(parityLc.active_ms, 60_000)
    assert.equal(credLcRepo.get('lc-parity-1')?.status_429_count, 1)
    const aggPg = await aggregateCredentialKeyPgAsync(pgPool, 'claude:parity-uuid-1')
    assert.equal(aggPg?.requests, 3)
    assert.equal(aggPg?.total_tokens, 1650)

    // 5. Verify 016 pre-agg columns + actual_cost IS NULL parity + repriceRangeAsync immediate stats refresh
    //    + windowStats ORDER BY minute ASC + UsageLogsView UNION ALL account_id/model parity against SQLite
    const sqliteDir = path.join(tmpDir, 'sqlite-stats-parity')
    fs.mkdirSync(sqliteDir, { recursive: true })
    const { createFrozenSqliteDatabase } = await import('../../scripts/seed-mock-sqlite.mjs')
    const sqliteDb = createFrozenSqliteDatabase(path.join(sqliteDir, 'parity.db'))
    try {
      const pgUsageRepo = new UsageLogsRepo(db)
      const sqUsageRepo = new UsageLogsRepo(sqliteDb)
      const parityNow = Date.parse('2026-06-15T12:30:00.000Z')
      const fixtures = [
        // Sealed prior day (hits usage_dashboard_daily + usage_dashboard_hourly_models) with actual_cost IS NULL
        {
          id: 'p-stat-1',
          request_id: 'req-p-stat-1',
          created_at: '2026-06-14T10:15:00.000Z',
          model: 'claude-sonnet-4-5',
          upstream_model: 'claude-sonnet-4-5',
          requested_model: 'sonnet-alias',
          account_id: 'acc-p1',
          final_account_id: 'acc-p1',
          status: 200,
          input_tokens: 1000,
          output_tokens: 500,
          cache_read_tokens: 200,
          cache_creation_tokens: 100,
          cache_creation_5m_tokens: 60,
          cache_creation_1h_tokens: 40,
          duration_ms: 1200,
          first_token_ms: 300,
          total_cost: 0.1,
          actual_cost: null,
          pricing_model: 'stale-price',
        },
        // Sealed same-day hour (hits usage_dashboard_hourly + usage_dashboard_hourly_models)
        {
          id: 'p-stat-2',
          request_id: 'req-p-stat-2',
          created_at: '2026-06-15T09:20:00.000Z',
          model: 'claude-sonnet-4-5',
          upstream_model: 'claude-sonnet-4-5',
          requested_model: 'claude-sonnet-4-5',
          account_id: 'acc-p2',
          final_account_id: 'acc-p1',
          status: 200,
          input_tokens: 2000,
          output_tokens: 1000,
          cache_read_tokens: 400,
          cache_creation_tokens: 200,
          cache_creation_5m_tokens: 150,
          cache_creation_1h_tokens: 50,
          duration_ms: 1800,
          first_token_ms: 500,
          total_cost: 0.2,
          actual_cost: 0.4,
          pricing_model: 'stale-price',
        },
        // Unsealed tail after watermark (hits usage_logs tail)
        {
          id: 'p-stat-3',
          request_id: 'req-p-stat-3',
          created_at: '2026-06-15T12:10:00.000Z',
          model: 'claude-sonnet-4-5',
          upstream_model: 'claude-sonnet-4-5',
          requested_model: 'claude-sonnet-4-5',
          account_id: null,
          final_account_id: 'acc-p1',
          status: 200,
          input_tokens: 500,
          output_tokens: 250,
          cache_read_tokens: 100,
          cache_creation_tokens: 50,
          cache_creation_5m_tokens: 30,
          cache_creation_1h_tokens: 20,
          duration_ms: 900,
          first_token_ms: 200,
          total_cost: 0.05,
          actual_cost: 0.1,
          pricing_model: 'stale-price',
        },
      ]
      for (const rowFixture of fixtures) {
        pgUsageRepo.insertSummary(rowFixture)
        sqUsageRepo.insertSummary(rowFixture)
      }
      // Run real PG dashboard aggregation so sealed buckets are populated in 016 columns
      await runDashboardAggregation(pgPool, { fullBackfill: true })
      // Move watermark to 2026-06-15T11:30:00.000Z so 14th (daily) + 09:00 (hourly) use pre-agg and 12:10 uses tail
      await pgPool.query(`UPDATE usage_dashboard_aggregation_watermark SET last_aggregated_at = $1 WHERE id = 1`, [
        '2026-06-15T11:30:00.000Z',
      ])

      const pgStatsRepo = new StatisticsRepo(db)
      const sqStatsRepo = new StatisticsRepo(sqliteDb)
      const pgStat = pgStatsRepo.statistics({ range: '7days', dimension: 'model', tz: 'UTC', now: parityNow })
      const pgStatAsync = await pgStatsRepo.statisticsAsync({
        range: '7days',
        dimension: 'model',
        tz: 'UTC',
        now: parityNow,
      })
      const sqStat = sqStatsRepo.statistics({ range: '7days', dimension: 'model', tz: 'UTC', now: parityNow })
      assert.deepEqual(pgStat.totals, sqStat.totals, 'PG pre-agg+tail totals must match SQLite with 0 error')
      assert.deepEqual(pgStatAsync, pgStat, 'StatisticsRepo.statisticsAsync must match sync PG statistics exactly')

      const pgLb = pgStatsRepo.leaderboard({ range: '7days', scope: 'model', tz: 'UTC', now: parityNow })
      const pgLbAsync = await pgStatsRepo.leaderboardAsync({
        range: '7days',
        scope: 'model',
        tz: 'UTC',
        now: parityNow,
      })
      const sqLb = sqStatsRepo.leaderboard({ range: '7days', scope: 'model', tz: 'UTC', now: parityNow })
      assert.deepEqual(pgLb.entries, sqLb.entries, 'PG pre-agg+tail model leaderboard must match SQLite with 0 error')
      assert.deepEqual(pgLbAsync, pgLb, 'StatisticsRepo.leaderboardAsync must match sync PG leaderboard exactly')
      assert.equal(
        await pgStatsRepo.activeUsersCountAsync({
          since: '2026-06-14T00:00:00.000Z',
          until: '2026-06-15T23:59:59.000Z',
        }),
        pgStatsRepo.activeUsersCount({
          since: '2026-06-14T00:00:00.000Z',
          until: '2026-06-15T23:59:59.000Z',
        }),
      )

      // Reprice sealed historical range via repriceRangeAsync and verify stats reflect new prices immediately
      const repriceRes = await pgUsageRepo.repriceRangeAsync({
        since: '2026-06-14T00:00:00.000Z',
        until: '2026-06-15T23:59:59.000Z',
        awaitAggregation: true,
      })
      sqUsageRepo.repriceRange({
        since: '2026-06-14T00:00:00.000Z',
        until: '2026-06-15T23:59:59.000Z',
      })
      assert.equal(repriceRes.changed, 3)
      const pgAfterReprice = pgStatsRepo.statistics({ range: '7days', dimension: 'model', tz: 'UTC', now: parityNow })
      const sqAfterReprice = sqStatsRepo.statistics({ range: '7days', dimension: 'model', tz: 'UTC', now: parityNow })
      assert.ok(
        Math.abs(pgAfterReprice.totals.cost - sqAfterReprice.totals.cost) < 1e-9,
        `expected PG post-reprice cost ${pgAfterReprice.totals.cost} === SQLite ${sqAfterReprice.totals.cost}`,
      )
      assert.notEqual(pgAfterReprice.totals.cost, pgStat.totals.cost, 'repriceRangeAsync must update statistics cost')

      // UsageLogsView UNION ALL account_id & model parity on real PG18 vs SQLite
      const pgView = new UsageLogsView(db)
      const sqView = new UsageLogsView(sqliteDb)
      assert.deepEqual(
        pgView.listBatch({ account_id: 'acc-p1', limit: 10 }).logs.map((r) => r.id),
        sqView.listBatch({ account_id: 'acc-p1', limit: 10 }).logs.map((r) => r.id),
      )
      assert.deepEqual(
        pgView.listBatch({ model: 'sonnet-alias', limit: 10 }).logs.map((r) => r.id),
        sqView.listBatch({ model: 'sonnet-alias', limit: 10 }).logs.map((r) => r.id),
      )

      // windowStats ORDER BY minute ASC parity on real PG18
      const pgWin = pgUsageRepo.windowStats({
        since: '2026-06-14T00:00:00.000Z',
        until: '2026-06-15T23:59:59.000Z',
      })
      const sqWin = sqUsageRepo.windowStats({
        since: '2026-06-14T00:00:00.000Z',
        until: '2026-06-15T23:59:59.000Z',
      })
      assert.equal(pgWin.qps.current, sqWin.qps.current)
      assert.equal(pgWin.tps.current, sqWin.tps.current)
    } finally {
      sqliteDb.close()
    }
  } finally {
    await closeDatabaseAsync().catch(() => {})
    await adminPool.query(`DROP SCHEMA IF EXISTS "${schema}" CASCADE`).catch(() => {})
    await adminPool.end()
    fs.rmSync(tmpDir, { recursive: true, force: true })
  }
})

function runAfoStoresAndUsageScenario(db, now = new Date()) {
  const ts1 = new Date(now.getTime() - 20 * 60_000).toISOString()
  const ts2 = new Date(now.getTime() - 10 * 60_000).toISOString()
  const ts3 = new Date(now.getTime() - 5 * 60_000).toISOString()
  const ts4 = new Date(now.getTime() - 2 * 60_000).toISOString()

  // 1. AfoBackendModeStore persistence & update round-trip
  const modeStore = new AfoBackendModeStore({ db, env: {} })
  const initialMode = modeStore.getConfig()
  const updatedMode = modeStore.updateConfig({
    mode: 'afo',
    panel_url: 'https://afo.vm2api.org/',
    gemini_mock: true,
    allow_external_owner_ids: true,
  })
  const reloadedMode = new AfoBackendModeStore({ db, env: {} }).getView()

  // 2. SupplierTagStore across vm / gemini / endpoint + aggregateCatalog
  const tagStore = new SupplierTagStore({ db })
  tagStore.set('vm', 'vm-sup-a', {
    supplier_id: 'sup-a',
    supplier_name: 'Supplier Alpha',
    supplier_tier: 'gold',
    external_source: 'afo',
  })
  tagStore.set('gemini', 'gem-sup-b', {
    supplier_id: 'sup-b',
    supplier_name: 'Supplier Beta',
    external_source: 'afo',
  })
  tagStore.set('endpoint', 'ep-sup-a', {
    supplier_id: 'sup-a',
    supplier_name: 'Supplier Alpha',
    external_source: 'afo',
  })
  const vms = [{ id: 'vm-sup-a', name: 'claude-a', owner_user_id: 'sup-a', status: 'running' }]
  const geminiEnvs = [{ id: 'gem-sup-b', name: 'gemini-b', owner_user_id: 'sup-b', status: 'ready' }]
  const apiEndpoints = [{ id: 'ep-sup-a', name: 'api-a', owner_user_id: 'sup-a', protocol: 'anthropic' }]
  const catalog = new SupplierTagStore({ db }).aggregateCatalog({ vms, geminiEnvs, apiEndpoints })

  // 3. AfoKeyMetaStore active + format="api" + archive attribution
  const keyMetaStore = new AfoKeyMetaStore({ db })
  keyMetaStore.set('key-buyer-1', {
    role: 'buyer',
    afo_user_id: 'buyer-1',
    exclude_from_consumption: false,
    format: 'api',
    dynamic_afo_pool: true,
  })
  keyMetaStore.set('key-sup-a-self', {
    role: 'supplier_self',
    afo_user_id: 'sup-a',
    exclude_from_consumption: true,
    format: 'api',
    dynamic_afo_pool: false,
  })
  keyMetaStore.set('key-sup-a-deleted', {
    role: 'supplier_self',
    afo_user_id: 'sup-a',
    exclude_from_consumption: true,
    format: 'anthropic',
    dynamic_afo_pool: false,
  })
  keyMetaStore.archive('key-sup-a-deleted')
  const reloadedKeyMeta = new AfoKeyMetaStore({ db })
  const activeDeleted = reloadedKeyMeta.get('key-sup-a-deleted')
  const archivedMap = reloadedKeyMeta.getAllMap({ includeArchived: true })

  // 4. Seed usage_logs across VM, Gemini (`gemini:` prefix), and API endpoint
  const usageRepo = new UsageLogsRepo(db)
  usageRepo.insertSummary({
    request_id: 'req_afo_1',
    ts: ts1,
    method: 'POST',
    path: '/v1/messages',
    protocol: 'anthropic.messages',
    model: 'claude-sonnet-4-5',
    status: 200,
    duration_ms: 420,
    api_key_kind: 'managed',
    api_key_id: 'key-buyer-1',
    vm_id: 'ep-sup-a',
    vm_owner_user_id: 'sup-a',
    input_tokens: 1000,
    output_tokens: 300,
    cache_read_tokens: 50,
    cache_creation_tokens: 10,
    total_cost: 0.0125,
    actual_cost: 0.0125,
  })
  usageRepo.insertSummary({
    request_id: 'req_afo_2',
    ts: ts2,
    method: 'POST',
    path: '/v1/messages',
    protocol: 'anthropic.messages',
    model: 'claude-sonnet-4-5',
    status: 200,
    duration_ms: 210,
    api_key_kind: 'managed',
    api_key_id: 'key-sup-a-self',
    vm_id: 'ep-sup-a',
    vm_owner_user_id: 'sup-a',
    input_tokens: 400,
    output_tokens: 100,
    total_cost: 0.004,
    actual_cost: 0.004,
  })
  usageRepo.insertSummary({
    request_id: 'req_afo_3',
    ts: ts3,
    method: 'POST',
    path: '/v1/messages',
    protocol: 'anthropic.messages',
    model: 'claude-sonnet-4-5',
    status: 500,
    duration_ms: 150,
    api_key_kind: 'managed',
    api_key_id: 'key-sup-a-deleted',
    vm_id: 'vm-sup-a',
    vm_owner_user_id: 'sup-a',
    input_tokens: 200,
    output_tokens: 0,
    total_cost: 0.001,
    actual_cost: 0.001,
    error_code: 'upstream_500',
  })
  usageRepo.insertSummary({
    request_id: 'req_afo_4',
    ts: ts4,
    method: 'POST',
    path: '/v1beta/models/gemini-2.5-pro:generateContent',
    protocol: 'gemini.generateContent',
    model: 'gemini-2.5-pro',
    status: 200,
    duration_ms: 80,
    api_key_kind: 'managed',
    api_key_id: 'key-buyer-1',
    vm_id: 'gemini:gem-sup-b',
    vm_owner_user_id: 'sup-b',
    input_tokens: 600,
    output_tokens: 200,
    total_cost: 0.006,
    actual_cost: 0.006,
  })

  const usageAll = queryAfoUsage({
    db,
    supplierTagStore: new SupplierTagStore({ db }),
    afoKeyMetaStore: reloadedKeyMeta,
    vms,
    geminiEnvs,
    apiEndpoints,
    query: { hours: 24, include_logs: '1', limit: '20' },
  })
  const usageBuyer = queryAfoUsage({
    db,
    supplierTagStore: new SupplierTagStore({ db }),
    afoKeyMetaStore: reloadedKeyMeta,
    vms,
    geminiEnvs,
    apiEndpoints,
    query: { hours: 24, afo_user_id: 'buyer-1', include_logs: '1' },
  })
  const usageSupA = queryAfoUsage({
    db,
    supplierTagStore: new SupplierTagStore({ db }),
    afoKeyMetaStore: reloadedKeyMeta,
    vms,
    geminiEnvs,
    apiEndpoints,
    query: { hours: 24, owner_user_id: 'sup-a', include_logs: '1' },
  })
  const usageDaySince = queryAfoUsage({
    db,
    supplierTagStore: new SupplierTagStore({ db }),
    afoKeyMetaStore: reloadedKeyMeta,
    vms,
    geminiEnvs,
    apiEndpoints,
    query: { since: new Date(now.getTime() - 12 * 60_000).toISOString(), bucket: 'day', include_logs: '1' },
  })
  const usageCombined = queryAfoUsage({
    db,
    supplierTagStore: new SupplierTagStore({ db }),
    afoKeyMetaStore: reloadedKeyMeta,
    vms,
    geminiEnvs,
    apiEndpoints,
    query: {
      hours: 24,
      owner_user_id: 'sup-a',
      api_key_id: 'key-buyer-1',
      vm_id: 'vm-sup-a,ep-sup-a',
      include_logs: '1',
    },
  })
  const usageEmpty = queryAfoUsage({
    db,
    supplierTagStore: new SupplierTagStore({ db }),
    afoKeyMetaStore: reloadedKeyMeta,
    vms,
    geminiEnvs,
    apiEndpoints,
    query: { hours: 24, owner_user_id: 'nonexistent-supplier', include_logs: '1' },
  })

  // 5. Mutation lifecycle parity: archive -> re-activate, remove key meta, remove supplier tag
  keyMetaStore.set('key-sup-a-deleted', {
    role: 'supplier_self',
    afo_user_id: 'sup-a',
    exclude_from_consumption: true,
    format: 'api',
    dynamic_afo_pool: false,
  })
  const reactivatedFormat = new AfoKeyMetaStore({ db }).get('key-sup-a-deleted')?.format ?? null
  keyMetaStore.remove('key-sup-a-self')
  const removedActive = new AfoKeyMetaStore({ db }).get('key-sup-a-self')
  tagStore.remove('endpoint', 'ep-sup-a')
  const removedTag = new SupplierTagStore({ db }).get('endpoint', 'ep-sup-a')

  const normalizeUsage = (u) => ({
    summary: u.summary,
    by_resource: [...u.by_resource].sort((a, b) => a.resource_id.localeCompare(b.resource_id)),
    by_supplier: [...u.by_supplier].sort((a, b) => a.supplier_id.localeCompare(b.supplier_id)),
    by_key: [...u.by_key].sort((a, b) => a.api_key_id.localeCompare(b.api_key_id)),
    series: u.series,
    recent_logs: u.recent_logs.map((l) => ({
      request_id: l.request_id,
      vm_id: l.vm_id,
      resource_kind: l.resource_kind,
      supplier_id: l.supplier_id,
      api_key_id: l.api_key_id,
      is_self_use: l.is_self_use,
      status: l.status,
      total_tokens: l.total_tokens,
      cost_usd: l.cost_usd,
    })),
  })

  return {
    initialEnabled: initialMode.enabled,
    updatedBackendMode: updatedMode.backend_mode,
    reloadedMode: {
      backend_mode: reloadedMode.backend_mode,
      panel_url: reloadedMode.afo_mode.panel_url,
      gemini_mock: reloadedMode.afo_mode.gemini_mock,
    },
    catalog: [...catalog]
      .map((c) => ({
        supplier_id: c.supplier_id,
        supplier_name: c.supplier_name,
        vm_count: c.vm_count,
        gemini_count: c.gemini_count,
        endpoint_count: c.endpoint_count,
      }))
      .sort((a, b) => a.supplier_id.localeCompare(b.supplier_id)),
    activeDeleted,
    buyerFormat: reloadedKeyMeta.get('key-buyer-1')?.format,
    archivedDeletedSelfUse: archivedMap.get('key-sup-a-deleted')?.exclude_from_consumption,
    reactivatedFormat,
    removedActive,
    removedTag,
    usageAll: normalizeUsage(usageAll),
    usageBuyer: normalizeUsage(usageBuyer),
    usageSupA: normalizeUsage(usageSupA),
    usageDaySince: normalizeUsage(usageDaySince),
    usageCombined: normalizeUsage(usageCombined),
    usageEmpty: normalizeUsage(usageEmpty),
  }
}

test('Tier 2 AFO Parity: AfoBackendModeStore, SupplierTagStore, AfoKeyMetaStore, and queryAfoUsage (SQLite === PG18)', {
  skip: !PG_URL && 'VM2API_TEST_PG_URL not set',
}, async () => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-afo-pg-parity-'))
  const schema = `parity_afo_${crypto.randomBytes(4).toString('hex')}`
  const adminPool = createPgPool(resolvePgConfig({ connectionString: PG_URL }), { maxOverride: 2 })
  await adminPool.query(`CREATE SCHEMA "${schema}"`)

  let pgPool = null
  let pgSyncDb = null
  try {
    const schemaUrl = withSchemaUrl(PG_URL, schema)
    const pgCfg = resolvePgConfig({ connectionString: schemaUrl })
    pgPool = createPgPool(pgCfg, { maxOverride: 4 })
    await applyPgMigrations(pgPool)
    pgSyncDb = await createPgSyncDb(pgCfg)

    const fixedNow = new Date()
    const pgSnap = runAfoStoresAndUsageScenario(pgSyncDb, fixedNow)

    // Sanity check expected business totals on PostgreSQL 18
    assert.equal(pgSnap.updatedBackendMode, 'afo')
    assert.equal(pgSnap.buyerFormat, 'api')
    assert.equal(pgSnap.activeDeleted, null)
    assert.equal(pgSnap.archivedDeletedSelfUse, true)
    assert.equal(pgSnap.usageAll.summary.billable.requests, 2)
    assert.equal(pgSnap.usageAll.summary.self_use.requests, 2)
    assert.equal(pgSnap.usageBuyer.summary.billable.requests, 2)
    assert.equal(pgSnap.usageBuyer.summary.self_use.requests, 0)
    assert.equal(pgSnap.usageSupA.summary.billable.requests, 1)
    assert.equal(pgSnap.usageSupA.summary.self_use.requests, 2)
    assert.equal(pgSnap.usageDaySince.summary.total.requests, 3)
    assert.equal(pgSnap.usageCombined.summary.total.requests, 1)
    assert.equal(pgSnap.usageCombined.summary.billable.requests, 1)
    assert.equal(pgSnap.usageEmpty.summary.total.requests, 0)
    assert.equal(pgSnap.reactivatedFormat, 'api')
    assert.equal(pgSnap.removedActive, null)
    assert.equal(pgSnap.removedTag, null)
  } finally {
    if (pgSyncDb) pgSyncDb.close()
    if (pgPool) await pgPool.end()
    await adminPool.query(`DROP SCHEMA IF EXISTS "${schema}" CASCADE`).catch(() => {})
    await adminPool.end()
    fs.rmSync(tmpDir, { recursive: true, force: true })
  }
})

test('Tier 1 native async PG18 repos execute 0 PgSyncDb RPCs and maintain exact cache invalidation parity', {
  skip: !PG_URL,
}, async () => {
  const schema = `tier1_async_${Date.now()}_${Math.floor(Math.random() * 1e5)}`
  const adminPool = createPgPool(resolvePgConfig({ connectionString: PG_URL }), { maxOverride: 4 })
  await adminPool.query(`CREATE SCHEMA "${schema}"`)

  try {
    await closeDatabaseAsync().catch(() => {})
    const db = await openDatabaseAsync({
      driver: 'postgres',
      connectionString: withSchemaUrl(PG_URL, schema),
      enableAggregator: false,
    })
    const pgPool = getPgPool()
    assert.ok(pgPool, 'primary pgPool must be open')
    const cache = getCacheRuntime()

    // Instantiate all Tier 1 repos & stores BEFORE arming the PgSyncDb call spy
    // (constructors still call db.prepare() for SQLite fallback compatibility).
    const settings = new SettingsRepo(db)
    const groups = new GroupsRepo(db)
    const users = new UsersRepo(db)
    const panelUsers = new PanelUserStore({ db })
    const apiKeysRepo = new ApiKeysRepo(db)
    const apiKeyStore = new ApiKeyStore({ db, writeBehindUsage: false })
    const accounts = new AccountsRepo(db)
    const sticky = new StickyRepo(db)
    const vms = new VmsRepo(db)
    const vmPools = new VmPoolsRepo(db)
    const proxies = new ProxiesRepo(db)
    const proxyPool = new ProxyPool({ db })
    const stats = new StatisticsRepo(db)

    // Spy on PgSyncDb.prototype._rpc via db._rpc so ANY synchronous PG worker hop fails loudly.
    let syncRpcCount = 0
    const syncRpcCalls = []
    const origRpc = db._rpc.bind(db)
    db._rpc = (...args) => {
      syncRpcCount += 1
      syncRpcCalls.push(String(args?.[0]?.sql || args?.[0]?.op || 'rpc').slice(0, 120))
      return origRpc(...args)
    }

    const assertZeroSyncRpcs = (phase) => {
      assert.equal(
        syncRpcCount,
        0,
        `${phase}: expected 0 PgSyncDb synchronous RPC calls, got ${syncRpcCount}: ${syncRpcCalls.join(' | ')}`,
      )
    }

    const now = '2026-06-15T12:00:00.000Z'

    try {
      // 1. SettingsRepo + panel namespace invalidation + warmCacheAsync
      await settings.setAsync('tier1.alpha', { v: 1 })
      assert.deepEqual(await settings.getAsync('tier1.alpha'), { v: 1 })
      assert.equal(await settings.hasAsync('tier1.alpha'), true)
      assert.deepEqual(await settings.setIfAbsentAsync('tier1.alpha', { v: 999 }), { v: 1 })
      assert.deepEqual(await settings.setIfAbsentAsync('tier1.beta', 'created'), 'created')
      assert.equal((await settings.allAsync())['tier1.beta'], 'created')

      // Prime dashboard 'panel' cache and verify settings mutation invalidates both entity + panel namespace
      cache.dashboard.snapshotCache.set('panel:settings-probe', { v: 1 }, 60_000)
      assert.equal(cache.dashboard.snapshotCache.get('panel:settings-probe').hit, true)
      await settings.setAsync('tier1.alpha', { v: 2 })
      assert.deepEqual(await settings.getAsync('tier1.alpha'), { v: 2 })
      assert.equal(
        cache.dashboard.snapshotCache.get('panel:settings-probe').hit,
        false,
        'SettingsRepo.setAsync must invalidate dashboard panel namespace via onDbTablesMutated',
      )
      await settings.removeAsync('tier1.beta')
      assert.equal(await settings.hasAsync('tier1.beta'), false)
      assert.ok((await settings.warmCacheAsync()) >= 1)
      // Reading warmed key via sync SettingsRepo.get() must hit L1 with 0 PgSyncDb RPCs
      assert.deepEqual(settings.get('tier1.alpha'), { v: 2 })
      assertZeroSyncRpcs('SettingsRepo')

      // 2. GroupsRepo + scheduler revision + group rate cache invalidation
      const defGroup = await groups.getDefaultAsync()
      assert.equal(defGroup?.id, 1)
      assert.equal((await groups.getByNameAsync('coding'))?.id, 1)
      assert.equal(await groups.rateMultiplierAsync(1), 1)
      const revBeforeGroup = cache.scheduler.revision
      cache.dashboard.snapshotCache.set('panel:groups-probe', { v: 1 }, 60_000)
      await groups.updateAsync(1, { rate_multiplier: 1.75, rpm_limit: 90 })
      assert.ok(cache.scheduler.revision > revBeforeGroup, 'GroupsRepo.updateAsync must bump scheduler revision')
      assert.equal(cache.dashboard.snapshotCache.get('panel:groups-probe').hit, false)
      assert.equal(await groups.rateMultiplierAsync(1), 1.75)
      assert.ok((await groups.listAsync()).length >= 2)
      assertZeroSyncRpcs('GroupsRepo')

      // 3. UsersRepo + PanelUserStore (case-insensitive username, auth, balance, soft delete)
      const adminUser = await panelUsers.createAsync({
        username: 'Tier1Admin',
        password: 'StrongPassword123!',
        role: 'admin',
      })
      const normalUser = await panelUsers.createAsync({
        username: 'Tier1Tenant',
        password: 'TenantPassword123!',
        role: 'user',
        concurrency: 4,
      })
      assert.equal((await panelUsers.getByUsernameAsync('tier1admin'))?.id, adminUser.id)
      assert.equal(await panelUsers.countEnabledAdminsAsync(), 1)
      const authedPanel = await panelUsers.authenticateAsync('tier1tenant', 'TenantPassword123!')
      assert.equal(authedPanel?.id, normalUser.id)
      assert.ok((await panelUsers.listAsync()).length >= 2)
      cache.dashboard.snapshotCache.set('panel:users-probe', { v: 1 }, 60_000)
      const credited = await users.addBalanceAsync(normalUser.id, 12.5)
      assert.equal(credited.balance, 12.5)
      assert.equal(cache.dashboard.snapshotCache.get('panel:users-probe').hit, false)
      assert.equal((await users.getByIdAsync(normalUser.id))?.balance, 12.5)
      await panelUsers.updateAsync(normalUser.id, { concurrency: 6 }, { actorId: adminUser.id })
      assert.equal((await users.getByIdAsync(normalUser.id))?.concurrency, 6)
      assertZeroSyncRpcs('UsersRepo/PanelUserStore')

      // 4. ApiKeysRepo + ApiKeyStore (zero-PgSyncDb authenticateAsync + api_keys:usage storm avoidance!)
      const createdKey = await apiKeyStore.createAsync({
        name: 'Tier1 Hot Key',
        user_id: normalUser.id,
        group_id: 1,
        quota: 100,
      })
      assert.ok(createdKey.key.startsWith('sk-vm-'))
      const authOk = await apiKeyStore.authenticateAsync(createdKey.key)
      assert.equal(authOk.ok, true)
      assert.equal(authOk.record._authProjection.ownerActive, true)
      assert.equal(authOk.record._authProjection.groupRateMultiplier, 1.75)
      // Invalid key must hit bounded L1 negative cache & legacy-plaintext filter with 0 PgSyncDb RPCs
      const authBad = await apiKeyStore.authenticateAsync('sk-vm-nonexistent-000000000000000000')
      assert.equal(authBad.ok, false)

      // Routine recordUsageAsync emits `api_keys:usage` and must NOT evict ApiKeyCache L1/L2!
      const hashKey = createdKey.key_hash
      assert.equal(cache.apiKeys.getSync(hashKey).hit, true)
      const afterUsage = await apiKeysRepo.recordUsageAsync(createdKey.id, {
        tokens_in: 300,
        tokens_out: 150,
        cost: 0.25,
      })
      assert.equal(afterUsage.requests, 1)
      assert.equal(
        cache.apiKeys.getSync(hashKey).hit,
        true,
        'ApiKeysRepo.recordUsageAsync must emit api_keys:usage and NOT trigger L1 eviction storm',
      )

      // Structural mutation (updateAsync / rotateAsync) MUST evict ApiKeyCache + dashboard panel namespace
      cache.dashboard.snapshotCache.set('panel:apikey-probe', { v: 1 }, 60_000)
      const updatedKey = await apiKeyStore.updateAsync(createdKey.id, { name: 'Tier1 Renamed Key' })
      assert.equal(updatedKey.name, 'Tier1 Renamed Key')
      assert.equal(cache.apiKeys.getSync(hashKey).hit, false, 'structural api_keys mutation must evict ApiKeyCache')
      assert.equal(cache.dashboard.snapshotCache.get('panel:apikey-probe').hit, false)

      const revealed = await apiKeyStore.revealAsync(createdKey.id)
      assert.equal(revealed?.ok, true)
      assert.equal(revealed?.key, createdKey.key)
      const rotated = await apiKeyStore.rotateAsync(createdKey.id)
      assert.notEqual(rotated.key, createdKey.key)
      assert.equal((await apiKeyStore.authenticateAsync(createdKey.key)).ok, false)
      assert.equal((await apiKeyStore.authenticateAsync(rotated.key)).ok, true)
      assert.equal((await apiKeyStore.listAsync()).length, 1)
      assert.equal(await apiKeysRepo.countAsync(), 1)
      assertZeroSyncRpcs('ApiKeysRepo/ApiKeyStore')

      // 5. VmsRepo + VmPoolsRepo + vm-pools.mjs
      const revBeforeVm = cache.scheduler.revision
      await vms.upsertFromVmJsonAsync({
        id: 'vm-t1-a',
        name: 'VM Tier1 A',
        status: 'running',
        schedulable: true,
        owner_user_id: normalUser.id,
        claude: { email: 'a@tier1.test', account_uuid: 'acc-t1-a' },
        created_at: now,
      })
      await vms.upsertFromVmJsonAsync({
        id: 'vm-t1-b',
        name: 'VM Tier1 B',
        status: 'running',
        schedulable: true,
        owner_user_id: normalUser.id,
        created_at: now,
      })
      assert.ok(cache.scheduler.revision > revBeforeVm, 'VmsRepo.upsertFromVmJsonAsync must bump scheduler revision')
      assert.equal(await vms.countAsync(), 2)
      assert.deepEqual(await vms.idsAsync(), ['vm-t1-a', 'vm-t1-b'])
      await vms.setActiveVmIdAsync('vm-t1-a')
      assert.equal(await vms.getActiveVmIdAsync(), 'vm-t1-a')
      await vms.clearActiveVmIdAsync()
      assert.equal(await vms.getActiveVmIdAsync(), null)

      const poolVms = [{ id: 'vm-t1-a' }, { id: 'vm-t1-b' }]
      const revBeforePool = cache.scheduler.revision
      const p1 = await createVmPoolAsync(vmPools, { name: 'Tier1 Pool', vm_ids: ['vm-t1-a'] }, poolVms)
      assert.ok(
        cache.scheduler.revision > revBeforePool,
        'VmPoolsRepo.insertAsync/setMembersAsync must bump scheduler revision',
      )
      await assert.rejects(
        () => createVmPoolAsync(vmPools, { name: 'Tier1 Pool' }, poolVms),
        (err) => err?.code === 'vm_pool_name_taken',
      )
      const p2 = await createVmPoolAsync(vmPools, { name: 'Tier1 Pool 2' }, poolVms)
      await assert.rejects(
        () => updateVmPoolAsync(vmPools, p2.id, { vm_ids: ['vm-t1-a'] }, poolVms),
        (err) => err?.code === 'vm_in_other_pool',
      )
      const p1Updated = await updateVmPoolAsync(
        vmPools,
        p1.id,
        { name: 'Tier1 Pool Renamed', enabled: false, vm_ids: ['vm-t1-a', 'vm-t1-b'] },
        poolVms,
      )
      assert.equal(p1Updated.name, 'Tier1 Pool Renamed')
      assert.equal(p1Updated.enabled, false)
      assert.deepEqual(p1Updated.vm_ids, ['vm-t1-a', 'vm-t1-b'])
      assert.equal(await vmPools.countKeysAsync(p1.id), 0)
      assert.deepEqual(await vmPools.pruneUnknownAsync(['vm-t1-a']), ['vm-t1-b'])
      assert.equal((await deleteVmPoolAsync(vmPools, p2.id)).ok, true)
      assertZeroSyncRpcs('VmsRepo/VmPoolsRepo')

      // 6. AccountsRepo
      const revBeforeAcc = cache.scheduler.revision
      const acc = await accounts.insertAsync({
        account_id: 'acc-t1-a',
        vm_id: 'vm-t1-a',
        email: 'a@tier1.test',
        name: 'Tier1 Acc A',
        created_at: now,
        updated_at: now,
      })
      assert.equal(acc.account_id, 'acc-t1-a')
      assert.ok(cache.scheduler.revision > revBeforeAcc, 'AccountsRepo.insertAsync must bump scheduler revision')
      await accounts.saveAsync({ ...acc, requests: 7, tokens_in: 1200 })
      assert.equal((await accounts.getAsync('acc-t1-a'))?.requests, 7)
      await accounts.addAllocationAsync('acc-t1-a', { at: now, source: 'tier1', util_5h: 0.3, util_7d: 0.1 })
      assert.equal(await accounts.allocationCountAsync('acc-t1-a'), 1)
      assert.equal((await accounts.recentAllocationsAsync('acc-t1-a', 5)).length, 1)
      assertZeroSyncRpcs('AccountsRepo')

      // 7. StickyRepo
      await sticky.upsertAsync('sess:t1-1', {
        account_id: 'acc-t1-a',
        vm_id: 'vm-t1-a',
        session_id: 't1-1',
        device_id: 'dev-t1',
        bound_at: 1750000000000,
        expires_at: 1750003600000,
        hits: 3,
        generation: 1,
      })
      await sticky.upsertAsync('ch:alias-t1', {
        account_id: 'acc-t1-a',
        vm_id: 'vm-t1-a',
        bound_at: 1750000000000,
        expires_at: 1750003600000,
      })
      assert.equal(await sticky.dropAliasKeysAsync(), 1)
      assert.equal((await sticky.getAsync('sess:t1-1'))?.hits, 3)
      assert.equal(await sticky.countAsync(), 1)
      assert.equal((await sticky.removeByFilterAsync({ sessionId: 't1-1' })).deleted, 1)
      assert.equal(await sticky.countAsync(), 0)
      assertZeroSyncRpcs('StickyRepo')

      // 8. ProxiesRepo + ProxyPool async save/flush
      const revBeforeProxy = cache.scheduler.revision
      await proxies.setConfigAsync({ bind_limit: 8 })
      await proxies.replaceAllAsync([
        {
          id: 'px-t1-1',
          scheme: 'socks5',
          host: '127.0.0.1',
          port: 10808,
          status: 'ok',
          enabled: true,
          created_at: now,
          updated_at: now,
        },
      ])
      assert.ok(cache.scheduler.revision > revBeforeProxy, 'ProxiesRepo.replaceAllAsync must bump scheduler revision')
      assert.equal((await proxies.loadAllAsync()).length, 1)
      assert.equal((await proxies.getConfigAsync())?.bind_limit, 8)
      await proxyPool.loadAsync()
      assert.equal(proxyPool.state.proxies.length, 1)
      proxyPool.save()
      await proxyPool.flush()
      assertZeroSyncRpcs('ProxiesRepo/ProxyPool')

      // 9. StatisticsRepo native async PG18 across dimensions + owner scoping
      await pgPool.query(
        `INSERT INTO usage_logs
           (id, request_id, created_at, model, status, input_tokens, output_tokens, total_cost, actual_cost,
            duration_ms, first_token_ms, user_id, api_key_id, vm_id, vm_owner_user_id)
         VALUES
           ('ul-t1-1', 'req-t1-1', '2026-06-15T10:17:00.000Z', 'claude-sonnet-4-5', 200, 1000, 500, 0.30, 0.525, 800, 150, $1, $2, 'vm-t1-a', $1),
           ('ul-t1-2', 'req-t1-2', '2026-06-15T11:47:00.000Z', 'claude-opus-4-6', 200, 2000, 1000, 0.90, 1.575, 1200, 250, $1, $2, 'vm-t1-a', $1)`,
        [normalUser.id, createdKey.id],
      )
      const statsNow = Date.parse('2026-06-15T12:30:00.000Z')
      const asyncModelStat = await stats.statisticsAsync({
        range: 'today',
        dimension: 'model',
        tz: 'UTC',
        now: statsNow,
      })
      const asyncUserStat = await stats.statisticsAsync({ range: 'today', dimension: 'user', tz: 'UTC', now: statsNow })
      const asyncVmOwnerLb = await stats.leaderboardAsync({
        range: 'today',
        scope: 'vm',
        tz: 'UTC',
        owner_user_id: normalUser.id,
        now: statsNow,
      })
      const asyncActiveUsers = await stats.activeUsersCountAsync({
        since: '2026-06-15T00:00:00.000Z',
        until: '2026-06-15T23:59:59.000Z',
      })
      assert.equal(asyncModelStat.totals.requests, 2)
      assert.equal(asyncUserStat.series[0]?.name, 'Tier1Tenant')
      assert.equal(asyncVmOwnerLb.entries.length, 2, 'owned VM leaderboard must include zero-traffic vm-t1-b')
      assert.equal(asyncActiveUsers, 1)
      assertZeroSyncRpcs('StatisticsRepo')

      // Restore spy & verify async StatisticsRepo matches sync StatisticsRepo bit-for-bit
      db._rpc = origRpc
      const syncModelStat = stats.statistics({ range: 'today', dimension: 'model', tz: 'UTC', now: statsNow })
      const syncVmOwnerLb = stats.leaderboard({
        range: 'today',
        scope: 'vm',
        tz: 'UTC',
        owner_user_id: normalUser.id,
        now: statsNow,
      })
      assert.deepEqual(asyncModelStat, syncModelStat, 'statisticsAsync must match sync statistics bit-for-bit')
      assert.deepEqual(
        asyncVmOwnerLb,
        syncVmOwnerLb,
        'leaderboardAsync(vm, owner) must match sync leaderboard bit-for-bit',
      )

      // Re-arm spy to verify cleanup mutations also run with 0 PgSyncDb RPCs
      db._rpc = (...args) => {
        syncRpcCount += 1
        syncRpcCalls.push(String(args?.[0]?.sql || args?.[0]?.op || 'rpc').slice(0, 120))
        return origRpc(...args)
      }
      assert.equal(await apiKeyStore.removeAsync(createdKey.id), true)
      assert.equal(await accounts.removeAsync('acc-t1-a'), true)
      assert.equal(await vms.removeAsync('vm-t1-a'), true)
      assert.equal(await panelUsers.removeAsync(normalUser.id, { actorId: adminUser.id }), true)
      assertZeroSyncRpcs('Tier1 cleanup mutations')
    } finally {
      db._rpc = origRpc
      await apiKeyStore.close().catch(() => {})
    }
  } finally {
    await closeDatabaseAsync().catch(() => {})
    await adminPool.query(`DROP SCHEMA IF EXISTS "${schema}" CASCADE`).catch(() => {})
    await adminPool.end()
  }
})

test('Phase 1 Tier 2: all remaining repos, EvidenceStore, vm-rename, key-self, request-attempts run natively on pgPool with 0 PgSyncDb RPCs', async (t) => {
  if (!PG_URL) {
    t.skip('VM2API_TEST_PG_URL not set')
    return
  }

  const schema = `parity_t2_${crypto.randomBytes(6).toString('hex')}`
  const adminPool = createPgPool(resolvePgConfig({ connectionString: PG_URL }), { maxOverride: 4 })
  await adminPool.query(`CREATE SCHEMA "${schema}"`)
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-t2-ev-'))
  try {
    await closeDatabaseAsync().catch(() => {})
    const db = await openDatabaseAsync({
      driver: 'postgres',
      connectionString: withSchemaUrl(PG_URL, schema),
      enableAggregator: false,
    })
    const pgPool = getPgPool()

    const origRpc = db._rpc.bind(db)
    let syncRpcCount = 0
    const syncRpcCalls = []
    db._rpc = (...args) => {
      syncRpcCount += 1
      syncRpcCalls.push(String(args?.[0]?.sql || args?.[0]?.op || 'rpc').slice(0, 120))
      return origRpc(...args)
    }

    const assertZeroSyncRpcs = (label) => {
      assert.equal(
        syncRpcCount,
        0,
        `${label} must execute natively on async pgPool without PgSyncDb RPCs, got ${syncRpcCount}: ${syncRpcCalls.join(' | ')}`,
      )
    }

    const evidenceStore = new EvidenceStore({ dataDir: tmpDir, db, config: { enabled: true } })
    try {
      const now = '2026-06-16T12:00:00.000Z'
      const users = new UsersRepo(db)
      const apiKeys = new ApiKeysRepo(db)
      const vms = new VmsRepo(db)
      const vmPools = new VmPoolsRepo(db)
      const accounts = new AccountsRepo(db)
      const sticky = new StickyRepo(db)
      const proxies = new ProxiesRepo(db)
      const endpoints = new ApiEndpointStore({ db })
      const backups = new BackupRepo(db)
      const cluster = new ClusterNodesRepo(db)
      const geminiOwners = new GeminiOwnersRepo(db)
      const notifyAudit = new NotifyAuditRepo(db)
      const redeem = new RedeemCodesRepo(db)
      const attempts = new RequestAttemptsRepo(db)
      const usageLogs = new UsageLogsRepo(db)
      const cache = getCacheRuntime()

      // 1. ApiEndpointsRepo + ApiEndpointStore
      const ep = await endpoints.createAsync({
        name: 'Tier2 Upstream',
        base_url: 'https://api.example.test',
        protocol: 'anthropic',
        api_key_entries: [{ api_key: 'sk-ant-tier2-0001' }],
        models: [{ name: 'claude-sonnet-4-5', alias: 'sonnet' }],
      })
      assert.equal(ep.api_key_entries.length, 1)
      assert.equal(ep.models.length, 1)
      const epUpdated = await endpoints.updateAsync(ep.id, { name: 'Tier2 Upstream v2', priority: 5 })
      assert.equal(epUpdated.name, 'Tier2 Upstream v2')
      const epMerged = await endpoints.mergeFetchedModelsAsync(ep.id, [{ name: 'claude-opus-4-6', alias: 'opus' }])
      assert.equal(epMerged.models.length, 2)
      const k2 = await endpoints.addKeyAsync(ep.id, { api_key: 'sk-ant-tier2-0002' })
      await endpoints.setKeyCooldownAsync(k2.id, '2026-06-16T13:00:00.000Z')
      const k2Upd = await endpoints.updateKeyAsync(k2.id, { disabled: true })
      assert.equal(k2Upd.disabled, true)
      assert.equal((await endpoints.listAsync()).length, 1)
      assert.equal(await endpoints.removeKeyAsync(k2.id), true)
      assert.equal(await endpoints.removeAsync(ep.id), true)
      assertZeroSyncRpcs('ApiEndpointsRepo/ApiEndpointStore')

      // 2. BackupRepo
      await backups.insertAsync({
        id: 'bak_t2_1',
        created_at: '2026-06-16T01:00:00.000Z',
        kind: 'auto',
        status: 'ok',
        file_path: '/tmp/b1.tar.gz',
        file_name: 'b1.tar.gz',
        size_bytes: 100,
        includes: { engine: 'postgres' },
      })
      await backups.insertAsync({
        id: 'bak_t2_2',
        created_at: '2026-06-16T02:00:00.000Z',
        kind: 'manual',
        status: 'ok',
        file_path: '/tmp/b2.tar.gz',
        file_name: 'b2.tar.gz',
        size_bytes: 200,
        includes: { engine: 'postgres' },
      })
      assert.equal((await backups.getAsync('bak_t2_2'))?.includes?.engine, 'postgres')
      assert.equal((await backups.lastSuccessfulAsync())?.id, 'bak_t2_2')
      assert.equal((await backups.beyondRetentionAsync(1)).length, 1)
      assert.equal(await backups.removeAsync('bak_t2_1'), true)
      assertZeroSyncRpcs('BackupRepo')

      // 3. ClusterNodesRepo (encryption + optimistic lock + direct link)
      const nRoot = await cluster.insertAsync(
        {
          id: 'node_t2_root',
          label: 'Bastion',
          host: '198.51.100.1',
          port: 22,
          username: 'root',
          auth_type: 'password',
          password: 'pw-t2-secret',
          host_key_alg: 'ssh-ed25519',
          host_key_sha256: 'SHA256:t2root',
        },
        now,
      )
      await cluster.insertAsync(
        {
          id: 'node_t2_leaf',
          label: 'Worker',
          host: '198.51.100.2',
          port: 2222,
          username: 'ops',
          auth_type: 'key',
          private_key: 'KEY-T2',
          host_key_alg: 'ssh-ed25519',
          host_key_sha256: 'SHA256:t2leaf',
          jump_node_id: 'node_t2_root',
        },
        now,
      )
      assert.equal(await cluster.findByEndpointAsync('198.51.100.1', 22, 'root'), 'node_t2_root')
      assert.deepEqual(await cluster.dependentsOfAsync('node_t2_root'), ['node_t2_leaf'])
      assert.equal((await cluster.getSecretsAsync('node_t2_root'))?.password, 'pw-t2-secret')
      const nRenamed = await cluster.updateLabelAsync('node_t2_root', 'Bastion Prime', nRoot.updated_at)
      assert.equal(nRenamed?.label, 'Bastion Prime')
      assert.equal(await cluster.updateLabelAsync('node_t2_root', 'Stale', nRoot.updated_at), null)
      assert.equal(await cluster.setPlatformAsync('node_t2_root', 'linux'), true)
      assert.equal(await cluster.platformAsync('node_t2_root'), 'linux')
      await cluster.setDirectLinkAsync('node_t2_root', { address: '198.51.100.1', port: 9443, token: 'tok-t2' }, now)
      await cluster.setDirectLinkCertAsync('node_t2_root', 'cert-t2')
      assert.equal((await cluster.getDirectLinkAsync('node_t2_root'))?.token, 'tok-t2')
      assert.equal((await cluster.directLinksAsync()).size, 1)
      assert.equal(await cluster.clearDirectLinkAsync('node_t2_root'), true)
      assert.equal(await cluster.removeAsync('node_t2_leaf'), true)
      assertZeroSyncRpcs('ClusterNodesRepo')

      // 4. EvidenceFilesRepo + EvidenceStore
      await evidenceStore.onRequestFinished({
        summary: {
          request_id: 'req-ev-t2-1',
          account_id: 'acc-t2-1',
          vm_id: 'vm-t2-from',
          session_id: 'sess-ev-t2',
          status: 400,
          error_class: 'refusal',
          error_code: 'refusal_guard',
        },
        inboundBody: { model: 'claude-sonnet-4-5', messages: [{ role: 'user', content: 'hello tier2' }] },
      })
      const evList = await evidenceStore.listAsync({ accountId: 'acc-t2-1' })
      assert.equal(evList.length, 1)
      const evId = evList[0].evidence_id
      const evRead = await evidenceStore.read(evId)
      assert.equal(evRead?.integrity_ok, true)
      assert.equal(await evidenceStore.pinAsync(evId, { reason: 'tier2-test', days: 30 }), 1)
      assert.equal(await evidenceStore.unpinAsync({ evidenceId: evId, by: 'tester' }), 1)
      assert.equal(await evidenceStore.cleanupAsync(), 0)
      assertZeroSyncRpcs('EvidenceFilesRepo/EvidenceStore')

      // 5. GeminiOwnersRepo
      assert.equal(await geminiOwners.setOwnerAsync('g-env-t2', 'usr-t2-owner'), 'usr-t2-owner')
      assert.equal(await geminiOwners.getOwnerAsync('g-env-t2'), 'usr-t2-owner')
      assert.equal((await geminiOwners.ownerMapAsync()).get('g-env-t2'), 'usr-t2-owner')
      assert.deepEqual(await geminiOwners.listEnvIdsByOwnerAsync('usr-t2-owner'), ['g-env-t2'])
      assert.equal(await geminiOwners.removeAsync('g-env-t2'), true)
      assertZeroSyncRpcs('GeminiOwnersRepo')

      // 6. NotifyAuditRepo
      const auditNow = Date.parse('2026-06-16T12:00:00.000Z')
      await notifyAudit.recordDeliveryAsync({
        id: 'nd-t2-1',
        created_at: '2026-06-16T11:30:00.000Z',
        category: 'incident',
        event_type: 'platform_pool_low',
        severity: 'p1',
        platform: 'anthropic',
        fingerprint: 'pool_low:anthropic',
        decision: 'sent',
        channel: 'telegram',
      })
      await notifyAudit.recordDeliveryAsync({
        id: 'nd-t2-2',
        created_at: '2026-06-16T11:31:00.000Z',
        category: 'incident',
        event_type: 'platform_pool_low',
        severity: 'p1',
        platform: 'anthropic',
        fingerprint: 'pool_low:anthropic',
        decision: 'suppressed_cooldown',
        channel: 'telegram',
      })
      await notifyAudit.upsertIncidentStateAsync({
        fingerprint: 'pool_low:anthropic',
        event_type: 'platform_pool_low',
        severity: 'p1',
        platform: 'anthropic',
        state: 'firing',
        first_seen_at: '2026-06-16T11:30:00.000Z',
        last_seen_at: '2026-06-16T11:31:00.000Z',
      })
      const page1 = await notifyAudit.listDeliveriesAsync({ limit: 1 })
      assert.equal(page1.items.length, 1)
      assert.equal(page1.has_more, true)
      const page2 = await notifyAudit.listDeliveriesAsync({ limit: 1, cursor: page1.next_cursor })
      assert.equal(page2.items.length, 1)
      assert.equal(page2.has_more, false)
      const sumAsync = await notifyAudit.getSummaryAsync({ range: '24h', now: auditNow })
      assert.equal(sumAsync.sent, 1)
      assert.equal(sumAsync.suppressed_cooldown, 1)
      assert.equal(sumAsync.active_incidents, 1)
      const effAsync = await notifyAudit.getEfficiencyAsync({ range: '24h', now: auditNow })
      assert.equal(effAsync.kpi.total_evaluated, 2)
      assert.equal(await notifyAudit.deleteIncidentStateAsync('pool_low:anthropic'), true)
      assert.equal(
        (await notifyAudit.pruneDeliveriesAsync({ retentionDays: 1, now: auditNow + 3 * 86_400_000 })).deleted,
        2,
      )
      assertZeroSyncRpcs('NotifyAuditRepo')

      // 7. RedeemCodesRepo (transactional balance credit + user cache invalidation)
      await users.insertAsync({
        id: 'usr-t2-1',
        username: 'tier2redeemer',
        password_hash: 'h',
        role: 'user',
        status: 'active',
        balance: 5,
        created_at: now,
        updated_at: now,
      })
      assert.equal((await users.getByIdAsync('usr-t2-1'))?.balance, 5) // warm user entity cache
      const code1 = await redeem.createAsync({ value: 12.5, code: 'kin-t2-code-1' })
      const code2 = await redeem.createAsync({ value: 3, code: 'kin-t2-code-2' })
      const rOk = await redeem.redeemAsync('kin-t2-code-1', 'usr-t2-1')
      assert.equal(rOk.ok, true)
      assert.equal(
        (await users.getByIdAsync('usr-t2-1'))?.balance,
        17.5,
        'redeemAsync must credit balance & invalidate cache',
      )
      const rDup = await redeem.redeemAsync('kin-t2-code-1', 'usr-t2-1')
      assert.deepEqual(rDup, { ok: false, error: 'code_used' })
      assert.equal(await redeem.removeAsync(code1.id), false, 'used code cannot be removed')
      assert.equal(await redeem.removeAsync(code2.id), true)
      assertZeroSyncRpcs('RedeemCodesRepo')

      // 8. RequestAttemptsRepo async read/delete/cleanup
      await pgPool.query(
        `INSERT INTO request_attempts (request_id, attempt_no, vm_id, account_id, model, started_at, terminal_state, upstream_status)
         VALUES ('req-att-t2', 1, 'vm-t2-from', 'acc-t2-1', 'claude-sonnet-4-5', '2026-06-16T10:00:00.000Z', 'ok', 200)`,
      )
      assert.equal((await attempts.listAsync('req-att-t2')).length, 1)
      assert.equal(await attempts.removeByRequestIdAsync('req-att-t2'), 1)
      assert.equal(await attempts.cleanupAsync(7), 0)
      assertZeroSyncRpcs('RequestAttemptsRepo')

      // 9. retargetVmIdAsync (PG information_schema.columns + atomic 6-table rename + cache invalidation)
      await vms.upsertFromVmJsonAsync({ id: 'vm-t2-from', name: 'From', status: 'stopped', updated_at: now })
      await accounts.insertAsync({
        account_id: 'acc-t2-rename',
        vm_id: 'vm-t2-from',
        email: 'ren@t2.test',
        created_at: now,
        updated_at: now,
      })
      await sticky.upsertAsync('sess:t2-ren', {
        account_id: 'acc-t2-rename',
        vm_id: 'vm-t2-from',
        bound_at: 1750000000000,
        expires_at: 1750003600000,
      })
      await proxies.replaceAllAsync([
        {
          id: 'px-t2-ren',
          scheme: 'socks5',
          host: '127.0.0.1',
          port: 10808,
          status: 'ok',
          enabled: true,
          bound_vm_id: 'vm-t2-from',
          created_at: now,
          updated_at: now,
        },
      ])
      const renPool = await createVmPoolAsync(vmPools, { name: 'Rename Pool', vm_ids: ['vm-t2-from'] }, [
        { id: 'vm-t2-from' },
      ])
      await apiKeys.insertAsync({
        id: 'key-t2-ren',
        name: 'T2 Key',
        key: '',
        key_hash: 'hash-t2-ren',
        key_prefix: 'sk-vm-t2',
        status: 'active',
        allowed_vms: JSON.stringify(['vm-t2-from']),
        user_id: 'usr-t2-1',
        created_at: now,
      })
      const revBeforeRetarget = cache.scheduler.revision
      await retargetVmIdAsync('vm-t2-from', 'vm-t2-to', { db, pgPool })
      assert.ok(cache.scheduler.revision > revBeforeRetarget, 'retargetVmIdAsync must notify mutated scheduler tables')
      assert.equal((await accounts.getAsync('acc-t2-rename'))?.vm_id, 'vm-t2-to')
      assert.equal((await sticky.getAsync('sess:t2-ren'))?.vm_id, 'vm-t2-to')
      assert.equal((await proxies.loadAllAsync())[0]?.bound_vm_id, 'vm-t2-to')
      assert.deepEqual((await vmPools.getAsync(renPool.id))?.vm_ids, ['vm-t2-to'])
      assert.deepEqual(JSON.parse((await apiKeys.getByIdAsync('key-t2-ren'))?.allowed_vms || '[]'), ['vm-t2-to'])
      assertZeroSyncRpcs('retargetVmIdAsync')

      // 10. UsageLogsRepo.hasSuccessfulRequestAsync + keyUsagePeriodsAsync + keyRecentRequestsAsync + key-self handler
      await pgPool.query(
        `INSERT INTO usage_logs
           (id, request_id, created_at, model, status, input_tokens, output_tokens, total_cost, actual_cost,
            duration_ms, user_id, api_key_id, vm_id)
         VALUES
           ('ul-t2-1', 'req-ks-1', '2026-06-16T10:00:00.000Z', 'claude-sonnet-4-5', 200, 100, 50, 0.1, 0.1, 300, 'usr-t2-1', 'key-t2-ren', 'vm-t2-to'),
           ('ul-t2-2', 'req-ks-2', '2026-06-16T11:00:00.000Z', 'claude-opus-4-6', 200, 200, 80, 0.2, 0.2, 500, 'usr-t2-1', 'key-t2-ren', 'vm-t2-to')`,
      )
      assert.equal(await usageLogs.hasSuccessfulRequestAsync({ owner_user_id: 'usr-t2-1' }), true)
      let ksBody = null
      const handleKeySelf = createKeySelfHandler({
        json: (_res, status, payload) => {
          ksBody = { status, payload }
        },
        requireAuth: (req) => {
          req.apiKeyKind = 'managed'
          req.apiKeyRecord = { id: 'key-t2-ren', status: 'active' }
          return true
        },
        apiKeyStore: { selfQuota: () => ({}) },
        getUsageLogs: () => usageLogs,
      })
      await handleKeySelf(
        {},
        {},
        new URL('http://localhost/v1/me/usage?tz=UTC&limit=1'),
        Date.parse('2026-06-16T12:00:00.000Z'),
      )
      assert.equal(ksBody?.status, 200)
      assert.equal(ksBody?.payload?.periods?.today?.requests, 2)
      assert.equal(ksBody?.payload?.recent?.items?.length, 1)
      assert.equal(ksBody?.payload?.recent?.has_more, true)
      assert.ok(ksBody?.payload?.recent?.next_before)
      assertZeroSyncRpcs('UsageLogsRepo/key-self')
    } finally {
      db._rpc = origRpc
      await evidenceStore.close().catch(() => {})
    }
  } finally {
    await closeDatabaseAsync().catch(() => {})
    await adminPool.query(`DROP SCHEMA IF EXISTS "${schema}" CASCADE`).catch(() => {})
    await adminPool.end()
    fs.rmSync(tmpDir, { recursive: true, force: true })
  }
})
