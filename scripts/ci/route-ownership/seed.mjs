#!/usr/bin/env node
/**
 * Prepare a throwaway PostgreSQL database for scripts/ci/route-ownership: apply every migration with the
 * Node runner (the same one production uses), then insert one active API key whose hash the Rust gateway
 * will accept.
 *
 *   DATABASE_URL=... PROBE_KEY=... PROBE_SECRET=... node scripts/ci/route-ownership/seed.mjs
 *
 * PROBE_SECRET must be the VM2API_API_KEY_HASH_SECRET the gateway runs with (HMAC-SHA256 of the raw key).
 */
import crypto from 'node:crypto'
import pg from 'pg'
import { applyPgMigrations } from '../../../legacy/node/src/lib/db/pg/migrations-runner.mjs'

const { DATABASE_URL, PROBE_KEY, PROBE_SECRET } = process.env
if (!DATABASE_URL || !PROBE_KEY || !PROBE_SECRET) {
  console.error('DATABASE_URL, PROBE_KEY and PROBE_SECRET are required')
  process.exit(2)
}

const pool = new pg.Pool({ connectionString: DATABASE_URL, max: 2 })
try {
  await applyPgMigrations(pool)
  const hash = crypto.createHmac('sha256', PROBE_SECRET).update(PROBE_KEY).digest('hex')
  const now = new Date().toISOString()
  await pool.query(
    `INSERT INTO api_keys (id, name, key, status, key_hash, key_prefix, key_suffix, group_type, created_at, updated_at)
     VALUES ($1, 'route-ownership probe', $2, 'active', $3, $4, $5, 'all', $6, $6)
     ON CONFLICT (id) DO UPDATE SET key = EXCLUDED.key, key_hash = EXCLUDED.key_hash, status = 'active', updated_at = EXCLUDED.updated_at`,
    ['route-ownership-probe', `probe-${hash.slice(0, 16)}`, hash, PROBE_KEY.slice(0, 6), PROBE_KEY.slice(-4), now],
  )
  const { rows } = await pool.query(
    "SELECT count(*)::int AS n FROM information_schema.tables WHERE table_schema = 'public'",
  )
  console.log(`route-ownership seed: ${rows[0].n} tables, probe key ready`)
} finally {
  await pool.end()
}
