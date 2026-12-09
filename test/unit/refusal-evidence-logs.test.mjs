import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { RequestLogStore } from '../../src/lib/admin/request-log.mjs'
import {
  EVIDENCE_KIND_REFUSAL,
  EVIDENCE_KIND_SESSION_SNAPSHOT,
  EvidenceFilesRepo,
} from '../../src/lib/db/repos/evidence-files-repo.mjs'
import { RefusalDeviceBlocksRepo } from '../../src/lib/db/repos/refusal-device-blocks-repo.mjs'
import {
  archiveReferencedRefusalEvidence,
  archiveReferencedRefusalEvidencePgAsync,
  getRefusalEvidence,
  getRefusalEvidenceAttempts,
  pruneOrphanedRefusalEvidence,
  pruneOrphanedRefusalEvidencePgAsync,
} from '../../src/lib/db/repos/refusal-evidence-logs-repo.mjs'
import { RefusalGuardsRepo } from '../../src/lib/db/repos/refusal-guards-repo.mjs'
import { RefusalSessionBlocksRepo } from '../../src/lib/db/repos/refusal-session-blocks-repo.mjs'
import { RequestAttemptsRepo, rowToAttempt } from '../../src/lib/db/repos/request-attempts-repo.mjs'
import { UsageLogsRepo } from '../../src/lib/db/repos/usage-logs-repo.mjs'
import { UsageLogsView } from '../../src/lib/db/repos/usage-logs-view.mjs'
import { getTestPgUrl, openTestDatabase } from '../lib/pg-test-db.mjs'
async function withTempDb(fn) {
  if (!getTestPgUrl()) return null
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-refusal-evidence-'))
  const tdb = await openTestDatabase({ prefix: 'vm2api_refusal_ev' })
  try {
    return await fn({ db: tdb.db, pgPool: tdb.pgPool, dir })
  } finally {
    await tdb.close()
    fs.rmSync(dir, { recursive: true, force: true })
  }
}

function insertOldRequest(
  db,
  repo,
  {
    requestId,
    ts,
    sessionId = null,
    userId = null,
    apiKeyId = null,
    vmId = null,
    vmOwnerUserId = null,
    payloadText = 'secret prompt',
  },
) {
  repo.insertSummary({
    id: `log_${requestId}`,
    request_id: requestId,
    ts,
    method: 'POST',
    path: '/v1/messages',
    protocol: 'anthropic',
    model: 'claude-sonnet-4-6',
    status: 400,
    duration_ms: 120,
    session_id: sessionId,
    user_id: userId,
    api_key_id: apiKeyId,
    vm_id: vmId,
    vm_owner_user_id: vmOwnerUserId,
    account_id: 'acc-1',
    input_tokens: 100,
    output_tokens: 0,
    total_cost: 0.001,
    final_state: 'upstream_refusal',
    error_message: 'Output blocked by content filtering policy',
  })
  repo.insertDebug(requestId, ts, {
    request_id: requestId,
    ts,
    method: 'POST',
    path: '/v1/messages',
    status: 400,
    inbound_body: { messages: [{ role: 'user', content: payloadText }] },
    response: { status: 400, bytes: 64, body: { error: { message: 'policy refusal' } } },
  })
  db.prepare(
    `INSERT INTO request_attempts (request_id, attempt_no, vm_id, account_id, started_at, upstream_status, terminal_state, latency_ms)
     VALUES (?, 1, ?, 'acc-1', ?, 400, 'upstream_refusal', 120)`,
  ).run(requestId, vmId || 'vm-01', ts)
}

test('retention cleanup preserves summary, debug, and attempts for referenced ban/refusal logs while pruning normal logs', async () => {
  await withTempDb(async ({ db, dir }) => {
    const repo = new UsageLogsRepo(db)
    const view = new UsageLogsView(db)
    const devices = new RefusalDeviceBlocksRepo(db)
    const sessions = new RefusalSessionBlocksRepo(db)
    const guards = new RefusalGuardsRepo(db)
    const store = new RequestLogStore({ dir: path.join(dir, 'logs'), db })

    const oldTs = new Date(Date.now() - 30 * 86400_000).toISOString()
    insertOldRequest(db, repo, { requestId: 'req_normal', ts: oldTs, sessionId: 'sess_normal', payloadText: 'normal' })
    insertOldRequest(db, repo, {
      requestId: 'req_device',
      ts: oldTs,
      sessionId: 'sess_device',
      payloadText: 'device ban evidence',
    })
    insertOldRequest(db, repo, {
      requestId: 'req_session',
      ts: oldTs,
      sessionId: 'sess_blocked',
      payloadText: 'session ban evidence',
    })
    insertOldRequest(db, repo, {
      requestId: 'req_guard',
      ts: oldTs,
      sessionId: 'sess_guard',
      payloadText: 'guard evidence',
    })

    devices.block({ deviceId: 'dev-1', requestId: 'req_device', reason: 'policy_refusal' })
    sessions.block({ sessionId: 'sess_blocked', requestId: 'req_session', reason: 'policy_refusal' })
    guards.remember({
      fingerprint: 'a'.repeat(64),
      model: 'claude-sonnet-4-6',
      requestId: 'req_guard',
      errorMessage: 'blocked',
      preview: 'guard evidence',
    })

    const res = repo.cleanup({ retainDays: 7, debugRetainDays: 3 })
    db.prepare('DELETE FROM request_attempts WHERE started_at < ?').run(
      new Date(Date.now() - 7 * 86400_000).toISOString(),
    )

    assert.equal(res.usage_logs, 4)
    assert.equal(res.request_log_debug, 4)
    assert.equal(res.refusal_evidence_archived, 3)
    assert.equal(res.refusal_evidence_pruned, 0)

    // Normal unreferenced log is gone from everywhere.
    assert.equal(repo.getByRequestId('req_normal'), null)
    assert.equal(repo.getDebug('req_normal'), null)
    assert.equal(view.listBatch({ request_id: 'req_normal', include_muted: true, limit: 1 }).logs.length, 0)

    // Referenced ban/refusal logs remain readable across view, async view, debug, and attempts.
    for (const [reqId, expectedText, sid] of [
      ['req_device', 'device ban evidence', 'sess_device'],
      ['req_session', 'session ban evidence', 'sess_blocked'],
      ['req_guard', 'guard evidence', 'sess_guard'],
    ]) {
      const batch = view.listBatch({ request_id: reqId, session_id: sid, include_muted: true, limit: 1 })
      assert.equal(batch.logs.length, 1, `sync listBatch should return archived log for ${reqId}`)
      assert.equal(batch.logs[0].requestId, reqId)
      assert.equal(batch.logs[0].providerChain.length, 1)

      const asyncBatch = await view.listBatchAsync({
        request_id: reqId,
        session_id: sid,
        include_muted: true,
        limit: 1,
      })
      assert.equal(asyncBatch.logs.length, 1, `async listBatchAsync should return archived log for ${reqId}`)
      assert.equal(asyncBatch.logs[0].requestId, reqId)

      const dbg = store.getDebug(reqId)
      assert.ok(dbg, `debug payload should survive retention cleanup for ${reqId}`)
      assert.equal(dbg.inbound_body.messages[0].content, expectedText)

      const attempts = getRefusalEvidenceAttempts(db, reqId)
      assert.equal(attempts.length, 1)
      assert.equal(attempts[0].request_id, reqId)
    }

    // Account lifetime usage archive still received all 4 pruned rows without double counting.
    const archived = db
      .prepare('SELECT total_tokens FROM account_lifetime_usage_archive WHERE account_id = ?')
      .get('acc-1')
    assert.equal(archived.total_tokens, 400)
  })
})

test('debug maxBytes trim snapshots referenced debug payloads before evicting them', async () => {
  await withTempDb(({ db }) => {
    const repo = new UsageLogsRepo(db)
    const devices = new RefusalDeviceBlocksRepo(db)
    const nowTs = new Date().toISOString()

    insertOldRequest(db, repo, { requestId: 'req_keep_dbg', ts: nowTs, payloadText: 'x'.repeat(2000) })
    insertOldRequest(db, repo, { requestId: 'req_drop_dbg', ts: nowTs, payloadText: 'y'.repeat(2000) })
    devices.block({ deviceId: 'dev-maxbytes', requestId: 'req_keep_dbg', reason: 'policy_refusal' })

    // maxBytes=1 forces all request_log_debug rows to be evicted while usage_logs stays intact.
    const res = repo.cleanup({ retainDays: 7, debugRetainDays: 3, maxBytes: 1 })
    assert.equal(res.usage_logs, 0)
    assert.equal(res.debug_by_size, 2)
    assert.equal(repo.countDebug(), 0)

    assert.equal(repo.getDebug('req_drop_dbg'), null)
    const kept = repo.getDebug('req_keep_dbg')
    assert.ok(kept)
    assert.equal(kept.inbound_body.messages[0].content.length, 2000)
  })
})

test('archived refusal evidence enforces strict tenant owner isolation', async () => {
  await withTempDb(({ db }) => {
    const repo = new UsageLogsRepo(db)
    const view = new UsageLogsView(db)
    const sessions = new RefusalSessionBlocksRepo(db)
    const oldTs = new Date(Date.now() - 20 * 86400_000).toISOString()

    db.exec(`
      INSERT INTO users (id, email, username, password_hash) VALUES ('user-a', 'a@x', 'a', 'x'), ('user-b', 'b@x', 'b', 'x');
      INSERT INTO api_keys (id, name, key, user_id, deleted_at) VALUES
        ('key-a-live', 'live', 'sk-a1', 'user-a', NULL),
        ('key-a-del', 'del', 'sk-a2', 'user-a', '2026-01-01T00:00:00.000Z');
    `)

    insertOldRequest(db, repo, { requestId: 'req_tenant_a', ts: oldTs, userId: 'user-a', sessionId: 'sess-a' })
    insertOldRequest(db, repo, { requestId: 'req_key_live', ts: oldTs, apiKeyId: 'key-a-live', sessionId: 'sess-k1' })
    insertOldRequest(db, repo, { requestId: 'req_key_del', ts: oldTs, apiKeyId: 'key-a-del', sessionId: 'sess-k2' })
    insertOldRequest(db, repo, { requestId: 'req_vm_owner', ts: oldTs, vmOwnerUserId: 'user-a', sessionId: 'sess-v1' })

    sessions.block({ sessionId: 'sess-a', requestId: 'req_tenant_a', reason: 'policy_refusal' })
    sessions.block({ sessionId: 'sess-k1', requestId: 'req_key_live', reason: 'policy_refusal' })
    sessions.block({ sessionId: 'sess-k2', requestId: 'req_key_del', reason: 'policy_refusal' })
    sessions.block({ sessionId: 'sess-v1', requestId: 'req_vm_owner', reason: 'policy_refusal' })
    repo.cleanup({ retainDays: 7, debugRetainDays: 3 })

    assert.equal(repo.belongsToOwner('req_tenant_a', 'user-a'), true)
    assert.equal(repo.belongsToOwner('req_tenant_a', 'user-b'), false)
    assert.equal(repo.belongsToOwner('req_key_live', 'user-a'), true)
    assert.equal(repo.belongsToOwner('req_key_live', 'user-b'), false)
    assert.equal(repo.belongsToOwner('req_key_del', 'user-a'), false)
    assert.equal(repo.belongsToOwner('req_vm_owner', 'user-a'), true)
    assert.equal(repo.belongsToOwner('req_vm_owner', 'user-b'), false)

    assert.equal(
      view.listBatch({ request_id: 'req_tenant_a', owner_user_id: 'user-a', include_muted: true }).logs.length,
      1,
    )
    assert.equal(
      view.listBatch({ request_id: 'req_tenant_a', owner_user_id: 'user-b', include_muted: true }).logs.length,
      0,
    )
    assert.equal(
      view.listBatch({ request_id: 'req_key_live', owner_user_id: 'user-a', include_muted: true }).logs.length,
      1,
    )
    assert.equal(
      view.listBatch({ request_id: 'req_key_del', owner_user_id: 'user-a', include_muted: true }).logs.length,
      0,
    )
    assert.equal(
      view.listBatch({ request_id: 'req_vm_owner', owner_user_id: 'user-a', include_muted: true }).logs.length,
      1,
    )
  })
})

test('orphaned refusal evidence is pruned only after all referencing ban/refusal rows are removed', async () => {
  await withTempDb(({ db }) => {
    const repo = new UsageLogsRepo(db)
    const devices = new RefusalDeviceBlocksRepo(db)
    const sessions = new RefusalSessionBlocksRepo(db)
    const oldTs = new Date(Date.now() - 20 * 86400_000).toISOString()

    // Same source_request_id referenced by both device block and session block.
    insertOldRequest(db, repo, { requestId: 'req_shared', ts: oldTs, sessionId: 'sess-shared' })
    devices.block({ deviceId: 'dev-shared', requestId: 'req_shared', reason: 'policy_refusal' })
    sessions.block({ sessionId: 'sess-shared', requestId: 'req_shared', reason: 'policy_refusal' })

    repo.cleanup({ retainDays: 7, debugRetainDays: 3 })
    assert.ok(getRefusalEvidence(db, 'req_shared'))

    // Removing only the device block must keep the evidence because session block still references it.
    devices.remove('dev-shared')
    assert.equal(pruneOrphanedRefusalEvidence(db), 0)
    assert.ok(getRefusalEvidence(db, 'req_shared'))

    // Removing the remaining session block allows GC to reclaim the snapshot.
    sessions.remove('sess-shared')
    assert.equal(pruneOrphanedRefusalEvidence(db), 1)
    assert.equal(getRefusalEvidence(db, 'req_shared'), null)
    assert.equal(repo.getDebug('req_shared'), null)
  })
})

test('RequestAttemptsRepo.cleanup archives referenced attempts before deleting and rowToAttempt normalizes archived rows', async () => {
  await withTempDb(({ db }) => {
    const repo = new UsageLogsRepo(db)
    const attemptsRepo = new RequestAttemptsRepo(db)
    const sessions = new RefusalSessionBlocksRepo(db)
    const oldTs = new Date(Date.now() - 20 * 86400_000).toISOString()

    insertOldRequest(db, repo, { requestId: 'req_startup_att', ts: oldTs, sessionId: 'sess-startup' })
    db.prepare(
      `UPDATE request_attempts
       SET error_details_json = ?, usage_json = ?, downstream_committed = 1, provider_attempt_id = 1
       WHERE request_id = ?`,
    ).run(
      JSON.stringify({ upstream_type: 'policy_refusal', message: 'blocked by policy' }),
      JSON.stringify({ input_tokens: 100, output_tokens: 5 }),
      'req_startup_att',
    )
    sessions.block({ sessionId: 'sess-startup', requestId: 'req_startup_att', reason: 'policy_refusal' })

    // Simulate startup cleanup running RequestAttemptsRepo.cleanup() before UsageLogsRepo.cleanup().
    assert.equal(attemptsRepo.cleanup(7), 1)
    assert.equal(attemptsRepo.list('req_startup_att').length, 0)

    const archived = getRefusalEvidenceAttempts(db, 'req_startup_att').map(rowToAttempt)
    assert.equal(archived.length, 1)
    assert.deepEqual(archived[0].error_details, { upstream_type: 'policy_refusal', message: 'blocked by policy' })
    assert.deepEqual(archived[0].usage, { input_tokens: 100, output_tokens: 5 })
    assert.equal(archived[0].downstream_committed, true)
    assert.equal(archived[0].upstream_type, 'policy_refusal')
  })
})

test('archiveReferencedRefusalEvidence refreshes attempts_json when live attempt rows finalize before pruning', async () => {
  await withTempDb(({ db }) => {
    const repo = new UsageLogsRepo(db)
    const sessions = new RefusalSessionBlocksRepo(db)
    const oldTs = new Date(Date.now() - 20 * 86400_000).toISOString()

    insertOldRequest(db, repo, { requestId: 'req_refresh_att', ts: oldTs, sessionId: 'sess-refresh' })
    // Put attempt in initial unfinished state first.
    db.prepare(
      'UPDATE request_attempts SET completed_at = NULL, upstream_status = NULL, terminal_state = NULL WHERE request_id = ?',
    ).run('req_refresh_att')
    sessions.block({ sessionId: 'sess-refresh', requestId: 'req_refresh_att', reason: 'policy_refusal' })

    // First archive sees unfinished attempt.
    assert.equal(archiveReferencedRefusalEvidence(db), 1)
    const initial = getRefusalEvidenceAttempts(db, 'req_refresh_att')
    assert.equal(initial[0].upstream_status, null)

    // Live attempt finalizes before retention deletes it.
    db.prepare(
      `UPDATE request_attempts
       SET completed_at = ?, upstream_status = 400, terminal_state = 'upstream_refusal', error_details_json = ?
       WHERE request_id = ?`,
    ).run(oldTs, JSON.stringify({ code: 'policy_violation' }), 'req_refresh_att')

    repo.cleanup({ retainDays: 7, debugRetainDays: 3 })
    db.prepare('DELETE FROM request_attempts WHERE request_id = ?').run('req_refresh_att')

    const finalized = getRefusalEvidenceAttempts(db, 'req_refresh_att').map(rowToAttempt)
    assert.equal(finalized.length, 1)
    assert.equal(finalized[0].upstream_status, 400)
    assert.equal(finalized[0].terminal_state, 'upstream_refusal')
    assert.deepEqual(finalized[0].error_details, { code: 'policy_violation' })
  })
})

test('UsageLogsView archived fallback enforces all SQL-backed filters alongside request_id', async () => {
  await withTempDb(({ db }) => {
    const repo = new UsageLogsRepo(db)
    const view = new UsageLogsView(db)
    const sessions = new RefusalSessionBlocksRepo(db)
    const oldTs = new Date(Date.now() - 20 * 86400_000).toISOString()

    insertOldRequest(db, repo, { requestId: 'req_filter_check', ts: oldTs, sessionId: 'sess-filter' })
    sessions.block({ sessionId: 'sess-filter', requestId: 'req_filter_check', reason: 'policy_refusal' })
    repo.cleanup({ retainDays: 7, debugRetainDays: 3 })

    // Matching filters return the archived row.
    assert.equal(
      view.listBatch({
        request_id: 'req_filter_check',
        status_code: 400,
        model: 'claude-sonnet-4-6',
        include_muted: true,
      }).logs.length,
      1,
    )
    // Non-matching status_code, model, or start_time must filter out the archived row.
    assert.equal(
      view.listBatch({ request_id: 'req_filter_check', status_code: 200, include_muted: true }).logs.length,
      0,
    )
    assert.equal(
      view.listBatch({ request_id: 'req_filter_check', model: 'claude-opus-4-6', include_muted: true }).logs.length,
      0,
    )
    assert.equal(
      view.listBatch({
        request_id: 'req_filter_check',
        start_time: new Date(Date.now() - 1 * 86400_000).toISOString(),
        include_muted: true,
      }).logs.length,
      0,
    )
  })
})

test('archiveReferencedRefusalEvidence merges live attempts into archived chain without dropping pruned earlier attempts', async () => {
  await withTempDb(({ db }) => {
    const repo = new UsageLogsRepo(db)
    const sessions = new RefusalSessionBlocksRepo(db)
    const oldTs = new Date(Date.now() - 10 * 86400_000).toISOString()
    const recentTs = new Date(Date.now() - 2 * 86400_000).toISOString()

    insertOldRequest(db, repo, { requestId: 'req_partial_chain', ts: oldTs, sessionId: 'sess-partial' })
    db.prepare(
      `INSERT INTO request_attempts (request_id, attempt_no, vm_id, account_id, started_at, upstream_status, terminal_state, latency_ms)
       VALUES (?, 2, 'vm-02', 'acc-2', ?, NULL, NULL, 50)`,
    ).run('req_partial_chain', recentTs)
    sessions.block({ sessionId: 'sess-partial', requestId: 'req_partial_chain', reason: 'policy_refusal' })

    // First archive captures both attempts [1, 2].
    assert.equal(archiveReferencedRefusalEvidence(db), 1)
    assert.deepEqual(
      getRefusalEvidenceAttempts(db, 'req_partial_chain').map((r) => r.attempt_no),
      [1, 2],
    )

    // Attempt 1 ages out while attempt 2 finalizes in live request_attempts.
    db.prepare('DELETE FROM request_attempts WHERE request_id = ? AND attempt_no = 1').run('req_partial_chain')
    db.prepare(
      `UPDATE request_attempts
       SET upstream_status = 400, terminal_state = 'upstream_refusal'
       WHERE request_id = ? AND attempt_no = 2`,
    ).run('req_partial_chain')

    // Next archive refreshes attempt 2 while preserving archived-only attempt 1.
    assert.equal(archiveReferencedRefusalEvidence(db), 1)
    const merged = getRefusalEvidenceAttempts(db, 'req_partial_chain')
    assert.deepEqual(
      merged.map((r) => r.attempt_no),
      [1, 2],
    )
    assert.equal(merged[0].vm_id, 'vm-01')
    assert.equal(merged[1].upstream_status, 400)
    assert.equal(merged[1].terminal_state, 'upstream_refusal')
  })
})

test('pruneOrphanedRefusalEvidence and PgAsync helpers ignore NULL/blank pinned request_ids, keep pinned rows in partial schemas, and tolerate non-array attempts_json', async (t) => {
  if (!getTestPgUrl()) return t.skip('VM2API_TEST_PG_URL not set')
  await withTempDb(async ({ db, pgPool }) => {
    const nowIso = '2026-12-08T02:00:00.000Z'
    const futureIso = '2026-12-09T02:00:00.000Z'

    await pgPool.query(
      `INSERT INTO refusal_guards (fingerprint, model, error_message, hit_count, first_seen_at, last_seen_at, expires_at, source_request_id)
         VALUES ('fp_pg_1', 'claude-sonnet-4-6', 'blocked', 1, $1, $1, $2, 'req_active')`,
      [nowIso, futureIso],
    )
    await pgPool.query(
      `INSERT INTO request_attempts (request_id, attempt_no, vm_id, account_id, started_at, upstream_status, terminal_state, latency_ms)
         VALUES ('req_active', 1, 'vm-01', 'acc-01', $1, 400, 'upstream_refusal', 42)`,
      [nowIso],
    )
    await pgPool.query(
      `INSERT INTO refusal_evidence_logs (request_id, attempts_json, created_at, updated_at)
         VALUES ('req_active', '{"unexpected":"object"}', $1, $1),
                ('req_orphan_async', '[]', $1, $1),
                ('req_orphan_sync', '[]', $1, $1),
                ('req_pinned', '[]', $1, $1)`,
      [nowIso],
    )
    await pgPool.query('ALTER TABLE evidence_files ALTER COLUMN request_id DROP NOT NULL')
    await pgPool.query(
      `INSERT INTO evidence_files (evidence_id, kind, request_id, path, sha256, created_at, pinned_until)
         VALUES ('ev_null', 'auth_event', NULL, 'a.gz', '00', $1, $2),
                ('ev_blank', 'session_snapshot', '', 's.gz', '11', $1, $2),
                ('ev_pin', 'refusal_request', 'req_pinned', 'r.gz', '22', $1, $2)`,
      [nowIso, futureIso],
    )

    const archivedCount = await archiveReferencedRefusalEvidencePgAsync(pgPool, { nowIso })
    assert.equal(archivedCount, 1)
    assert.equal(getRefusalEvidence(db, 'req_active')?.attempts?.length, 1)

    // Test sync pruning when NULL and blank pinned request_ids exist
    await pgPool.query(`DELETE FROM refusal_evidence_logs WHERE request_id = 'req_orphan_async'`)
    const syncPruned = pruneOrphanedRefusalEvidence(db, { nowIso })
    assert.equal(syncPruned, 1)
    assert.equal(getRefusalEvidence(db, 'req_orphan_sync'), null)
    assert.ok(getRefusalEvidence(db, 'req_pinned'))
    assert.ok(getRefusalEvidence(db, 'req_active'))

    // Test async PG pruning when NULL and blank pinned request_ids exist
    await pgPool.query(
      `INSERT INTO refusal_evidence_logs (request_id, attempts_json, created_at, updated_at)
         VALUES ('req_orphan_async', '[]', $1, $1)`,
      [nowIso],
    )
    const asyncPruned = await pruneOrphanedRefusalEvidencePgAsync(pgPool, { nowIso })
    assert.equal(asyncPruned, 1)
    assert.equal(getRefusalEvidence(db, 'req_orphan_async'), null)
    assert.ok(getRefusalEvidence(db, 'req_pinned'))

    // Partial schema fallback (missing refusal_session_blocks) must still preserve pinned evidence_files rows
    await pgPool.query('DROP TABLE refusal_session_blocks')
    await pgPool.query(
      `INSERT INTO refusal_evidence_logs (request_id, attempts_json, created_at, updated_at)
         VALUES ('req_orphan_partial', '[]', $1, $1)`,
      [nowIso],
    )
    const partialPruned = pruneOrphanedRefusalEvidence(db, { nowIso })
    assert.equal(partialPruned, 1)
    assert.equal(getRefusalEvidence(db, 'req_orphan_partial'), null)
    assert.ok(getRefusalEvidence(db, 'req_pinned'))
    assert.ok(getRefusalEvidence(db, 'req_active'))
  })
})

test('EvidenceFilesRepo normalizes PG18 numeric/NOT NULL columns, defaults omitted nowIso, clamps non-integer limits, and tolerates missing table', async (t) => {
  if (!getTestPgUrl()) {
    t.skip('VM2API_TEST_PG_URL not set')
    return
  }
  await withTempDb(async ({ db, pgPool }) => {
    const repo = new EvidenceFilesRepo(db, { pgPool })
    const pastIso = new Date(Date.now() - 3600_000).toISOString()
    const futureIso = new Date(Date.now() + 3600_000).toISOString()

    // 1) Omitted bytes/raw_bytes/created_at, string '0' hold, and float/NaN status survive PG18 NOT NULL & int4
    repo.insert({
      evidence_id: 'ev_sync_defaults',
      kind: EVIDENCE_KIND_SESSION_SNAPSHOT,
      request_id: 'req_ev_1',
      session_key: 'sess_ev_1',
      status: 429.9,
      path: '2026/12/ev1.json.gz',
      sha256: 'aa'.repeat(32),
      hold: '0',
    })
    await repo.insertAsync({
      evidence_id: 'ev_async_defaults',
      kind: EVIDENCE_KIND_REFUSAL,
      request_id: 'req_ev_2',
      account_id: 'acc_ev_1',
      status: Number.NaN,
      bytes: 2048.7,
      raw_bytes: -15,
      path: '2026/12/ev2.json.gz',
      sha256: 'bb'.repeat(32),
      hold: 'false',
      created_at: pastIso,
      pinned_until: pastIso,
    })

    const syncRow = repo.get('ev_sync_defaults')
    assert.equal(syncRow.bytes, 0)
    assert.equal(syncRow.raw_bytes, 0)
    assert.equal(syncRow.status, 429)
    assert.equal(syncRow.hold, false)
    assert.ok(syncRow.created_at)

    const asyncRow = await repo.getAsync('ev_async_defaults')
    assert.equal(asyncRow.bytes, 2048)
    assert.equal(asyncRow.raw_bytes, 0)
    assert.equal(asyncRow.status, null)
    assert.equal(asyncRow.hold, false)
    assert.equal(await repo.totalBytesAsync(), 2048)
    assert.equal(repo.totalBytes(), 2048)

    // 2) Omitted nowIso works across pinOne*, list*({ pinned }), listUnpinnedOldest*, listExpired*, unpin*, deleteIfUnpinned*
    assert.equal(await repo.pinOneAsync('ev_sync_defaults', { untilIso: futureIso, reason: 'audit' }), 1)
    const pinnedSync = repo.list({ pinned: true, limit: 2.9 })
    const pinnedAsync = await repo.listAsync({ pinned: true, limit: 2.9 })
    assert.deepEqual(
      pinnedSync.map((r) => r.evidence_id),
      ['ev_sync_defaults'],
    )
    assert.deepEqual(
      pinnedAsync.map((r) => r.evidence_id),
      ['ev_sync_defaults'],
    )
    // Expired pin ('ev_async_defaults' has pinned_until = pastIso) must appear in pinned: false & unpinned scanners
    const unpinnedAsync = await repo.listAsync({ pinned: false })
    assert.deepEqual(
      unpinnedAsync.map((r) => r.evidence_id),
      ['ev_async_defaults'],
    )
    const oldestUnpinned = await repo.listUnpinnedOldestAsync({ limit: Number.POSITIVE_INFINITY })
    assert.deepEqual(
      oldestUnpinned.map((r) => r.evidence_id),
      ['ev_async_defaults'],
    )
    const expired = await repo.listExpiredAsync({
      refusalCutoffIso: futureIso,
      snapshotCutoffIso: futureIso,
      limit: Number.POSITIVE_INFINITY,
    })
    assert.deepEqual(
      expired.map((r) => r.evidence_id),
      ['ev_async_defaults'],
    )

    assert.equal(await repo.unpinAsync({ evidenceId: 'ev_sync_defaults', by: 'admin' }), 1)
    assert.equal(await repo.deleteIfUnpinnedAsync('ev_async_defaults'), 1)
    assert.equal(repo.deleteIfReplaceable('ev_sync_defaults'), 1)

    // 3) Missing-table tolerance across remaining read/write methods
    await pgPool.query('DROP TABLE evidence_files')
    assert.equal(repo.findReplaceableSnapshot('sess_ev_1'), null)
    assert.equal(await repo.findReplaceableSnapshotAsync('sess_ev_1'), null)
    assert.equal(repo.holdSessionSnapshots('sess_ev_1'), 0)
    assert.equal(await repo.holdSessionSnapshotsAsync('sess_ev_1'), 0)
    assert.equal(repo.pinOne('ev_x', { untilIso: futureIso }), 0)
    assert.equal(await repo.pinOneAsync('ev_x', { untilIso: futureIso }), 0)
    assert.equal(repo.unpin({ evidenceId: 'ev_x' }), 0)
    assert.equal(await repo.unpinAsync({ evidenceId: 'ev_x' }), 0)
    assert.equal(repo.deleteIfUnpinned('ev_x'), 0)
    assert.equal(await repo.deleteIfUnpinnedAsync('ev_x'), 0)
  })
})
