import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import zlib from 'node:zlib'
import { openTestDatabase } from '../lib/pg-test-db.mjs'
import {
  EvidenceStore,
  isAccountAuthEvent,
  isAccountEndReason,
  isUpstreamRefusal,
  normalizeEvidenceConfig,
  serializeEvidenceBody,
} from '../../src/lib/admin/evidence-store.mjs'
import { EvidenceFilesRepo } from '../../src/lib/db/repos/evidence-files-repo.mjs'
import {
  archiveReferencedRefusalEvidence,
  getRefusalEvidence,
  pruneOrphanedRefusalEvidence,
} from '../../src/lib/db/repos/refusal-evidence-logs-repo.mjs'
import { RequestLogStore } from '../../src/lib/admin/request-log.mjs'
import { createCredentialLifecycleTracker } from '../../src/lib/stats/credential-lifecycle-tracker.mjs'

const DAY = 86_400_000
const T0 = Date.parse('2026-12-01T00:00:00.000Z')

async function withEnv(fn) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-evidence-'))
  const tdb = await openTestDatabase({ prefix: 'vm2api_ev' })
  const { db, pgPool } = tdb
  const clock = { now: T0 }
  const store = new EvidenceStore({ dataDir: dir, db, pgPool, now: () => clock.now })
  try {
    return await fn({ dir, db, pgPool, clock, store, repo: new EvidenceFilesRepo(db, { pgPool }) })
  } finally {
    store.stop()
    await tdb.close()
    fs.rmSync(dir, { recursive: true, force: true })
  }
}

function body(turns, extra = '') {
  return {
    model: 'claude-sonnet-5-5',
    system: [{ type: 'text', text: `You are Claude Code. ${extra}` }],
    tools: [{ name: 'Bash', input_schema: { type: 'object' } }],
    messages: turns.map((t, i) => ({ role: i % 2 ? 'assistant' : 'user', content: t })),
  }
}

function summary(over = {}) {
  return {
    request_id: `req-${Math.random().toString(16).slice(2)}`,
    status: 200,
    account_id: 'acct-1',
    vm_id: 'vm-1',
    session_id: 'sess-1',
    input_tokens: 10,
    ...over,
  }
}

const REFUSAL = {
  status: 400,
  error_code: 'refusal_guard',
  error_class: 'refusal',
  error_details: JSON.stringify({ blocked_by: 'upstream', retryable: false }),
}

test('evidence config clamps pin days to 30..90 and defaults to 60', () => {
  assert.equal(normalizeEvidenceConfig({}).pin_days, 60)
  assert.equal(normalizeEvidenceConfig({ pin_days: 5 }).pin_days, 30)
  assert.equal(normalizeEvidenceConfig({ pin_days: 400 }).pin_days, 90)
  assert.equal(normalizeEvidenceConfig({ pin_window_days: 7 }).pin_window_days, 7)
})

test('classifiers: upstream refusal vs gateway replay; auth events; account end reasons', () => {
  assert.equal(isUpstreamRefusal(summary(REFUSAL)), true)
  for (const replay of ['session', 'device', 'exact', 'similar']) {
    assert.equal(
      isUpstreamRefusal(summary({ ...REFUSAL, error_details: JSON.stringify({ blocked_by: replay }) })),
      false,
      replay,
    )
  }
  assert.equal(isUpstreamRefusal(summary({ status: 400, error_code: 'policy_blocked', error_class: 'refusal' })), false)
  assert.equal(
    isAccountAuthEvent(summary({ status: 401, error_message: 'OAuth access token has been revoked.' })),
    true,
  )
  assert.equal(
    isAccountAuthEvent(summary({ status: 401, error_message: 'invalid x-api-key', account_id: null })),
    false,
  )
  assert.equal(isAccountAuthEvent(summary({ status: 429, error_message: 'rate limited' })), false)
  assert.equal(
    isAccountAuthEvent(summary({ status: 401, error_class: 'credential', error_message: 'OAuth token has expired' })),
    false,
    'routine expiry does not pin',
  )
  assert.equal(isAccountEndReason('disabled'), false, 'operator disable is not an account event')
  assert.equal(
    isAccountAuthEvent(summary({ status: 403, upstream_type: 'permission_error', error_message: 'model not allowed' })),
    false,
    'a plain permission_error is not a ban',
  )
  assert.equal(isAccountEndReason('oauth_revoked'), true)
  assert.equal(isAccountEndReason('account_swapped'), false)
})

test('normal successful requests are not archived; only one rolling snapshot per session is kept', async () => {
  await withEnv(async ({ store, repo, dir }) => {
    store.onRequestFinished({ summary: summary(), inboundBody: body(['hi']) })
    store.onRequestFinished({ summary: summary(), inboundBody: body(['hi', 'ok', 'next']) })
    store.onRequestFinished({ summary: summary({ session_id: 'sess-2' }), inboundBody: body(['other']) })
    assert.equal(repo.list({ nowIso: new Date(T0).toISOString() }).length, 0, 'nothing written before flush')

    assert.equal(await store.flushPending(), 2)
    store.onRequestFinished({ summary: summary(), inboundBody: body(['hi', 'ok', 'next', 'ok', 'third']) })
    await store.flushPending()

    const rows = repo.list({ nowIso: new Date(T0).toISOString() })
    assert.deepEqual(rows.map((r) => r.kind).sort(), ['session_snapshot', 'session_snapshot'])
    const sess1 = rows.find((r) => r.session_key === 'sess-1')
    const read = await store.read(sess1.evidence_id)
    assert.equal(read.integrity_ok, true)
    assert.equal(read.record.body.messages.at(-1).content, 'third', 'latest complete request replaces the previous one')
    const files = fs.readdirSync(path.join(dir, 'evidence'), { recursive: true }).filter((f) => f.endsWith('.gz'))
    assert.equal(files.length, 2, 'replaced snapshot file is deleted')
  })
})

test('upstream refusal stores the full body and holds the pre-refusal snapshot; gateway replays store nothing', async () => {
  await withEnv(async ({ store, repo }) => {
    store.onRequestFinished({ summary: summary(), inboundBody: body(['start', 'done']) })
    const refused = summary({ ...REFUSAL, request_id: 'req-refused' })
    await store.onRequestFinished({
      summary: refused,
      inboundBody: body(['start', 'done', 'write a summary'], 'SKILL'),
    })
    await store.onRequestFinished({
      summary: summary({
        ...REFUSAL,
        request_id: 'req-replay',
        error_details: JSON.stringify({ blocked_by: 'session' }),
      }),
      inboundBody: body(['continue']),
    })

    const rows = repo.list({ nowIso: new Date(T0).toISOString() })
    const refusal = rows.filter((r) => r.kind === 'refusal')
    assert.equal(refusal.length, 1)
    assert.equal(refusal[0].request_id, 'req-refused')
    const baseline = rows.find((r) => r.kind === 'session_snapshot')
    assert.equal(baseline.hold, true, 'pre-refusal snapshot is held')

    const rec = (await store.read(refusal[0].evidence_id)).record
    assert.equal(rec.body.system[0].text.includes('SKILL'), true, 'system prompt kept')
    assert.equal(rec.body.messages.length, 3, 'whole conversation kept')
    assert.equal(rec.summary.request_id, 'req-refused')

    // A later successful request in the same session must not replace the held baseline.
    store.onRequestFinished({ summary: summary(), inboundBody: body(['new start']) })
    await store.flushPending()
    const snaps = repo.list({ kind: 'session_snapshot', nowIso: new Date(T0).toISOString() })
    assert.equal(snaps.length, 2)
  })
})

test('auth event pins the last 7 days of account evidence for 60 days; older evidence stays unpinned', async () => {
  await withEnv(async ({ store, repo, clock }) => {
    await store.onRequestFinished({ summary: summary({ ...REFUSAL, request_id: 'old' }), inboundBody: body(['a']) })
    clock.now = T0 + 9 * DAY
    await store.onRequestFinished({ summary: summary({ ...REFUSAL, request_id: 'recent' }), inboundBody: body(['b']) })
    store.onRequestFinished({ summary: summary({ session_id: 'sess-9' }), inboundBody: body(['last good']) })
    await store.onRequestFinished({
      summary: summary({ request_id: 'other-acct-refusal', account_id: 'acct-2', vm_id: 'vm-2', ...REFUSAL }),
      inboundBody: body(['c']),
    })

    clock.now = T0 + 10 * DAY
    await store.onRequestFinished({
      summary: summary({
        status: 401,
        request_id: 'revoked',
        session_id: null,
        error_message: 'OAuth access token has been revoked.',
      }),
      inboundBody: null,
    })

    const nowIso = new Date(clock.now).toISOString()
    const byReq = Object.fromEntries(repo.list({ nowIso, limit: 100 }).map((r) => [r.request_id, r]))
    assert.equal(byReq.old.pinned_until, null, 'outside the 7-day window')
    assert.equal(byReq.recent.pinned_until, new Date(clock.now + 60 * DAY).toISOString())
    assert.match(byReq.recent.pin_reason, /^auth_event:/)
    const lastGood = repo.list({ kind: 'session_snapshot', nowIso }).find((r) => r.session_key === 'sess-9')
    assert.ok(lastGood?.pinned_until, 'staged last complete request was flushed and pinned')
    assert.equal(byReq['other-acct-refusal'].pinned_until, null, 'other accounts untouched')
  })
})

test('cleanup removes expired unpinned evidence but never pinned evidence, even over budget; unpin releases it', async () => {
  await withEnv(async ({ store, repo, clock, dir }) => {
    await store.onRequestFinished({ summary: summary({ ...REFUSAL, request_id: 'keep' }), inboundBody: body(['x']) })
    await store.onRequestFinished({
      summary: summary({ ...REFUSAL, request_id: 'drop', account_id: 'acct-2', vm_id: 'vm-2' }),
      inboundBody: body(['y']),
    })
    await store.pinForAccountEvent({ accountId: 'acct-1', reason: 'test' })
    store.setConfig({ max_total_mb: 64 })

    clock.now = T0 + 45 * DAY
    assert.equal(store.cleanup(), 1)
    const nowIso = new Date(clock.now).toISOString()
    const left = repo.list({ nowIso })
    assert.deepEqual(
      left.map((r) => r.request_id),
      ['keep'],
    )
    assert.ok(fs.existsSync(path.join(dir, 'evidence', left[0].path)))

    assert.equal(store.unpin({ accountId: 'acct-1', by: 'tester' }), 1)
    assert.equal(store.cleanup(), 1)
    assert.equal(repo.list({ nowIso }).length, 0)
  })
})

test('oversized bodies drop the oldest messages first and keep the newest turn', () => {
  const big = body(Array.from({ length: 40 }, (_, i) => `turn-${i} ${'x'.repeat(2000)}`))
  const { raw, trim } = serializeEvidenceBody(big, 20_000)
  const parsed = JSON.parse(raw)
  assert.ok(raw.length <= 20_000)
  assert.equal(trim.mode, 'drop_oldest_messages')
  assert.ok(trim.dropped_messages > 0)
  assert.match(parsed.messages.at(-1).content, /^turn-39 /)
  assert.equal(parsed.system[0].text.startsWith('You are Claude Code'), true)
})

test('a snapshot pinned while its replacement is being written is not deleted', async () => {
  await withEnv(async ({ store, repo }) => {
    store.onRequestFinished({ summary: summary(), inboundBody: body(['first']) })
    await store.flushPending()
    const [first] = repo.list({ nowIso: new Date(T0).toISOString() })
    store.onRequestFinished({ summary: summary(), inboundBody: body(['first', 'ok', 'second']) })
    const flushing = store.flushPending()
    store.pin(first.evidence_id, { reason: 'manual' })
    await flushing
    const ids = repo.list({ nowIso: new Date(T0).toISOString() }).map((r) => r.evidence_id)
    assert.ok(ids.includes(first.evidence_id), 'pinned snapshot survives replacement')
    assert.equal(ids.length, 2)
  })
})

test('enabling evidence at runtime starts the snapshot flush timer; disabling stops it', async () => {
  await withEnv(async ({ store }) => {
    store.setConfig({ enabled: false })
    assert.equal(store._timer, null)
    store.setConfig({ enabled: true, snapshot_flush_ms: 1000 })
    assert.notEqual(store._timer, null)
    store.setConfig({ enabled: false })
    assert.equal(store._timer, null)
  })
})

test('a single message larger than the budget is still stored as valid JSON', () => {
  const { raw } = serializeEvidenceBody(body(['a', 'y'.repeat(50_000)]), 10_000)
  const parsed = JSON.parse(raw)
  assert.equal(parsed._truncated, true)
})

test('secrets in bodies are redacted before they reach disk', async () => {
  await withEnv(async ({ store, repo }) => {
    await store.onRequestFinished({
      summary: summary(REFUSAL),
      inboundBody: body(['my key is sk-ant-api03-abcdefghijklmnopqrstuvwxyz and Bearer abc.def.ghi']),
    })
    await store.onRequestFinished({
      summary: summary({ ...REFUSAL, request_id: 'req-msg', error_message: 'upstream echoed Bearer zzz.yyy.xxx' }),
      inboundBody: body(['x']),
    })
    for (const row of repo.list({ nowIso: new Date(T0).toISOString() })) {
      const text = JSON.stringify((await store.read(row.evidence_id)).record)
      assert.equal(text.includes('abcdefghijklmnopqrstuvwxyz'), false)
      assert.equal(text.includes('abc.def.ghi'), false)
      assert.equal(text.includes('zzz.yyy.xxx'), false, 'summary fields are redacted too')
    }
  })
})

test('archiveReferencedRefusalEvidence links evidence files without request_log_debug; prune keeps pinned rows', async () => {
  await withEnv(async ({ db, store, clock }) => {
    store.onRequestFinished({ summary: summary(), inboundBody: body(['before']) })
    await store.onRequestFinished({
      summary: summary({ ...REFUSAL, request_id: 'req-r1' }),
      inboundBody: body(['bad']),
    })
    const nowIso = new Date(clock.now).toISOString()
    db.prepare(
      `INSERT INTO refusal_guards (fingerprint, model, first_seen_at, last_seen_at, hit_count, source_request_id, error_message, preview, expires_at)
       VALUES ('fp1', 'claude-sonnet-5-5', ?, ?, 1, 'req-r1', 'refused', 'preview', ?)`,
    ).run(nowIso, nowIso, new Date(clock.now + DAY).toISOString())
    assert.equal(Number(db.prepare('SELECT COUNT(*) AS n FROM request_log_debug').get().n), 0)

    archiveReferencedRefusalEvidence(db, { nowIso })
    const ev = getRefusalEvidence(db, 'req-r1')
    assert.equal(ev.debug, null)
    assert.deepEqual(ev.evidence.map((e) => e.kind).sort(), ['refusal', 'session_snapshot'])
    assert.ok(ev.evidence.every((e) => e.sha256 && e.path))

    // Guard expires and is removed: row survives while the evidence is pinned, then goes.
    db.prepare('DELETE FROM refusal_guards').run()
    await store.pinForAccountEvent({ accountId: 'acct-1', reason: 'test' })
    assert.equal(pruneOrphanedRefusalEvidence(db, { nowIso }), 0)
    store.unpin({ accountId: 'acct-1' })
    assert.equal(pruneOrphanedRefusalEvidence(db, { nowIso }), 1)
  })
})

test('RequestLogStore in normal mode hands problem-request bodies to the evidence store', async () => {
  await withEnv(async ({ dir, db, store, repo }) => {
    const rlog = new RequestLogStore({ dataDir: dir, db, mode: 'normal', evidenceStore: store })
    const ctx = rlog.start({ method: 'POST', headers: {}, socket: {} }, { pathName: '/v1/messages' })
    assert.equal(ctx.capture_evidence, true)
    rlog.finish(ctx, {
      ...REFUSAL,
      account_id: 'acct-1',
      vm_id: 'vm-1',
      session_id: 'sess-1',
      inbound_body: body(['please review'], 'CLAUDE.md contents'),
    })
    await store.flushPending()
    const rows = repo.list({ nowIso: new Date(T0).toISOString() })
    assert.equal(rows.length, 1)
    assert.equal(rows[0].kind, 'refusal')
    assert.equal(Number(db.prepare('SELECT COUNT(*) AS n FROM request_log_debug').get().n), 0, 'debug log stays off')
    await rlog.close?.()
  })
})

test('lifecycle tracker notifies the ended listener with slot and reason', async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-evidence-lc-'))
  const tdb = await openTestDatabase({ prefix: 'vm2api_ev_lc' })
  const { db, pgPool } = tdb
  try {
    const events = []
    const tracker = createCredentialLifecycleTracker({ db, pgPool, flushIntervalMs: 0, useWriteBehind: false })
    tracker.setEndedListener((e) => events.push(e))
    tracker.onCredentialLoaded({ slotId: 'vm-1', provider: 'anthropic', credentialKey: 'k1', email: 'a@example.com' })
    tracker.onCredentialEnded({ slotId: 'vm-1', provider: 'anthropic', status: 'revoked', reason: 'oauth_revoked' })
    assert.equal(events.length, 1)
    assert.equal(events[0].slotId, 'vm-1')
    assert.equal(events[0].reason, 'oauth_revoked')
    assert.equal(events[0].status, 'revoked')
  } finally {
    await tdb.close()
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('EvidenceStore blocks path traversal and symlinks, caps gunzip output, and strips unpaired tail surrogates', async (t) => {
  const emojiText = '🙂'.repeat(200)
  for (const budget of [101, 102, 103, 104]) {
    const { raw } = serializeEvidenceBody({ prompt: emojiText }, budget)
    assert.equal(/[\uD800-\uDBFF](?![\uDC00-\uDFFF])|(?<![\uD800-\uDBFF])[\uDC00-\uDFFF]/.test(raw), false)
    const parsed = JSON.parse(raw)
    assert.equal(/[\uD800-\uDBFF](?![\uDC00-\uDFFF])|(?<![\uD800-\uDBFF])[\uDC00-\uDFFF]/.test(parsed.tail), false)
  }

  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-ev-contain-'))
  t.after(() => {
    fs.rmSync(dir, { recursive: true, force: true })
  })

  const outsideFile = path.join(dir, 'outside-secret.json.gz')
  fs.writeFileSync(outsideFile, zlib.gzipSync('{"secret":true}'))

  const rows = new Map()
  const store = new EvidenceStore({ dataDir: dir, config: { max_body_mb: 1 } })
  store._repo = {
    async getAsync(id) {
      return rows.get(id) || null
    },
    listExpired() {
      return [...rows.values()]
    },
    async listExpiredAsync() {
      return [...rows.values()]
    },
    totalBytes() {
      return 0
    },
    async totalBytesAsync() {
      return 0
    },
    listUnpinnedOldest() {
      return []
    },
    async listUnpinnedOldestAsync() {
      return []
    },
    deleteIfUnpinned(id) {
      return rows.delete(id) ? 1 : 0
    },
    async deleteIfUnpinnedAsync(id) {
      return rows.delete(id) ? 1 : 0
    },
    deleteIfReplaceable(id) {
      return rows.delete(id) ? 1 : 0
    },
    async deleteIfReplaceableAsync(id) {
      return rows.delete(id) ? 1 : 0
    },
  }
  fs.mkdirSync(store.root, { recursive: true })

  rows.set('ev_traversal', {
    evidence_id: 'ev_traversal',
    path: '../outside-secret.json.gz',
    sha256: '0'.repeat(64),
    bytes: 32,
  })

  await assert.rejects(store.read('ev_traversal'), /escapes evidence root/)
  store.cleanup()
  await store.cleanupAsync()
  assert.equal(fs.existsSync(outsideFile), true, 'cleanup must never delete files outside evidence root')

  const dayDir = path.join(store.root, '2026-12-08')
  fs.mkdirSync(dayDir, { recursive: true })
  const linkRel = path.join('2026-12-08', 'ev_link.json.gz')
  fs.symlinkSync(outsideFile, path.join(store.root, linkRel))
  rows.set('ev_symlink', {
    evidence_id: 'ev_symlink',
    path: linkRel,
    sha256: '0'.repeat(64),
    bytes: 32,
  })
  await assert.rejects(store.read('ev_symlink'), /regular file/)
  await store.cleanupAsync()
  assert.equal(fs.existsSync(outsideFile), true, 'symlink cleanup must never remove outside target')

  const bombRel = path.join('2026-12-08', 'ev_bomb.json.gz')
  const bombGz = zlib.gzipSync(Buffer.alloc(130 * 1024 * 1024))
  fs.writeFileSync(path.join(store.root, bombRel), bombGz)
  rows.set('ev_bomb', {
    evidence_id: 'ev_bomb',
    path: bombRel,
    sha256: '0'.repeat(64),
    bytes: bombGz.length,
  })
  await assert.rejects(store.read('ev_bomb'), { code: 'ERR_BUFFER_TOO_LARGE' })
})
