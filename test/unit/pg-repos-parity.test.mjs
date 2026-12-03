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
import { UsageLogsRepo } from '../../src/lib/db/repos/usage-logs-repo.mjs'
import { UsageLogsView } from '../../src/lib/db/repos/usage-logs-view.mjs'
import { StatisticsRepo } from '../../src/lib/db/repos/statistics-repo.mjs'

import { ThinkingOwnerStore } from '../../src/lib/pool/thinking-owner.mjs'
import { retargetVmId } from '../../src/lib/vm/vm-rename.mjs'
import { createCragShopHandler } from '../../src/lib/admin/crag-shop.mjs'
import { BackupService } from '../../src/lib/admin/backup-service.mjs'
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

    // Run on SQLite
    const sqliteDb = openDatabase({ dataDir: tmpDir, driver: 'sqlite', pooled: false })
    const sqliteSnap = await runAll22ReposScenario(sqliteDb)
    closeDatabase()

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
    const sqliteDb = (await import('../../src/lib/db/database.mjs')).createDatabase({
      dbPath: path.join(sqliteDir, 'parity.db'),
    })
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
      const sqStat = sqStatsRepo.statistics({ range: '7days', dimension: 'model', tz: 'UTC', now: parityNow })
      assert.deepEqual(pgStat.totals, sqStat.totals, 'PG pre-agg+tail totals must match SQLite with 0 error')

      const pgLb = pgStatsRepo.leaderboard({ range: '7days', scope: 'model', tz: 'UTC', now: parityNow })
      const sqLb = sqStatsRepo.leaderboard({ range: '7days', scope: 'model', tz: 'UTC', now: parityNow })
      assert.deepEqual(pgLb.entries, sqLb.entries, 'PG pre-agg+tail model leaderboard must match SQLite with 0 error')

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
    const sqliteDb = openDatabase({ dataDir: tmpDir, driver: 'sqlite', pooled: false })
    const sqliteSnap = runAfoStoresAndUsageScenario(sqliteDb, fixedNow)
    closeDatabase()

    const pgSnap = runAfoStoresAndUsageScenario(pgSyncDb, fixedNow)

    // Sanity check expected business totals first
    assert.equal(sqliteSnap.updatedBackendMode, 'afo')
    assert.equal(sqliteSnap.buyerFormat, 'api')
    assert.equal(sqliteSnap.activeDeleted, null)
    assert.equal(sqliteSnap.archivedDeletedSelfUse, true)
    assert.equal(sqliteSnap.usageAll.summary.billable.requests, 2)
    assert.equal(sqliteSnap.usageAll.summary.self_use.requests, 2)
    assert.equal(sqliteSnap.usageBuyer.summary.billable.requests, 2)
    assert.equal(sqliteSnap.usageBuyer.summary.self_use.requests, 0)
    assert.equal(sqliteSnap.usageSupA.summary.billable.requests, 1)
    assert.equal(sqliteSnap.usageSupA.summary.self_use.requests, 2)
    assert.equal(sqliteSnap.usageDaySince.summary.total.requests, 3)
    assert.equal(sqliteSnap.usageCombined.summary.total.requests, 1)
    assert.equal(sqliteSnap.usageCombined.summary.billable.requests, 1)
    assert.equal(sqliteSnap.usageEmpty.summary.total.requests, 0)
    assert.equal(sqliteSnap.reactivatedFormat, 'api')
    assert.equal(sqliteSnap.removedActive, null)
    assert.equal(sqliteSnap.removedTag, null)

    // Strict SQLite === PostgreSQL 18 parity
    assert.deepEqual(pgSnap, sqliteSnap)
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
