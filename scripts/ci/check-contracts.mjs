#!/usr/bin/env node
/**
 * Repo-level contract guard. Compares shared contract files against their byte-identical vendored
 * copies embedded by the Rust gateway. Exit 1 on any drift.
 *
 *   node scripts/ci/check-contracts.mjs
 */
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..')

// [source of truth, vendored copy].
export const COPY_PAIRS = [['contracts/routes.json', 'scheduler/crates/gateway-bin/assets/routes.json']]

export function findDrift(root = REPO_ROOT, pairs = COPY_PAIRS) {
  const drift = []
  for (const [source, copy] of pairs) {
    const a = fs.readFileSync(path.join(root, source))
    const b = fs.readFileSync(path.join(root, copy))
    if (!a.equals(b)) drift.push({ source, copy, sourceBytes: a.length, copyBytes: b.length })
  }
  return drift
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const drift = findDrift()
  for (const d of drift) {
    console.error(`[check-contracts] DRIFT ${d.source} (${d.sourceBytes} B) != ${d.copy} (${d.copyBytes} B)`)
  }
  if (drift.length) process.exit(1)
  console.log(`[check-contracts] OK ${COPY_PAIRS.length} vendored copies byte-identical`)
}
