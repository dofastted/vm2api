import assert from 'node:assert/strict'
import test from 'node:test'
import { PgLogWriter, normalizeDebugRecord } from '../../src/lib/db/pg/pg-log-writer.mjs'

const noopPool = {
  async query() {
    return { rows: [], rowCount: 0 }
  },
}

test('PgLogWriter defaults maxDebugBytes to 4 MiB and honors VM2API_PG_LOG_MAX_DEBUG_BYTES', () => {
  const prev = process.env.VM2API_PG_LOG_MAX_DEBUG_BYTES
  try {
    delete process.env.VM2API_PG_LOG_MAX_DEBUG_BYTES
    const defaultWriter = new PgLogWriter(noopPool)
    assert.equal(defaultWriter.maxDebugBytes, 4 * 1024 * 1024)

    process.env.VM2API_PG_LOG_MAX_DEBUG_BYTES = String(8 * 1024 * 1024)
    const envWriter = new PgLogWriter(noopPool)
    assert.equal(envWriter.maxDebugBytes, 8 * 1024 * 1024)

    // Explicit option takes precedence over env var
    const optWriter = new PgLogWriter(noopPool, { maxDebugBytes: 1024 * 1024 })
    assert.equal(optWriter.maxDebugBytes, 1024 * 1024)
  } finally {
    if (prev === undefined) delete process.env.VM2API_PG_LOG_MAX_DEBUG_BYTES
    else process.env.VM2API_PG_LOG_MAX_DEBUG_BYTES = prev
  }
})

test('normalizeDebugRecord preserves 600 KiB records under 4 MiB default and emits preview when oversized', () => {
  const medium = {
    id: 'log_medium',
    request_id: 'req-medium',
    ts: '2026-12-07T08:00:00.000Z',
    inbound_body: { text: 'a'.repeat(600 * 1024) },
  }
  const kept = normalizeDebugRecord('req-medium', medium.ts, medium)
  const keptParsed = JSON.parse(kept.record_json)
  assert.equal(keptParsed._truncated, undefined)
  assert.equal(keptParsed.inbound_body.text.length, 600 * 1024)

  const capped = normalizeDebugRecord('req-capped', medium.ts, medium, 2048)
  const cappedParsed = JSON.parse(capped.record_json)
  assert.equal(cappedParsed._truncated, true)
  assert.ok(cappedParsed._original_bytes > 2048)
  assert.equal(cappedParsed._max_bytes, 2048)
  assert.equal(typeof cappedParsed.preview, 'string')
  assert.ok(cappedParsed.preview.length > 0)
  assert.ok(Buffer.byteLength(capped.record_json, 'utf8') <= 2048)
})
