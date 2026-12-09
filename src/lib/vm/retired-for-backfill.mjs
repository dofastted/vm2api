/**
 * Reserve exits for accounts whose slots were retired before `proxies.retired_for` existed
 * (docs/slot-lifecycle.md §4). Goes through the running proxy pool: a direct row update would be
 * overwritten by the pool's next write-through.
 *
 * An exit that is bound now, a local egress, or one that already lists the account is skipped.
 */
const outcomeOf = (px, entry, isLocal) => {
  if (!px) return 'proxy_not_found'
  if (isLocal(px.id)) return 'local_egress'
  if ((px.bound_vm_ids || []).length) return 'bound'
  if (!entry.email && !entry.account_uuid) return 'no_account'
  const listed = (px.retired_for || []).some(
    (e) =>
      (entry.account_uuid && e.account_uuid === entry.account_uuid) ||
      (entry.email && String(e.email || '').toLowerCase() === entry.email),
  )
  return listed ? 'exists' : null
}

export function normalizeRetiredEntry(raw = {}) {
  const provider = String(raw.provider || 'anthropic')
  return {
    provider: /^(claude|anthropic)$/i.test(provider) ? 'anthropic' : provider,
    email: raw.email ? String(raw.email).toLowerCase() : null,
    account_uuid: raw.account_uuid ? String(raw.account_uuid) : null,
    slot_id: raw.slot_id ? String(raw.slot_id) : null,
    ...(raw.at && !Number.isNaN(Date.parse(raw.at)) ? { at: new Date(raw.at).toISOString() } : {}),
  }
}

export async function backfillRetiredFor({ proxyPool, isLocal = () => false, entries, dryRun = true }) {
  const counts = {}
  const results = []
  for (const raw of entries) {
    const id = String(raw?.proxy_id || '')
    const entry = normalizeRetiredEntry(raw)
    let outcome = outcomeOf(proxyPool.getById(id), entry, isLocal)
    if (!outcome) outcome = dryRun ? 'would_mark' : proxyPool.markRetired(id, entry)?.ok ? 'marked' : 'failed'
    counts[outcome] = (counts[outcome] || 0) + 1
    results.push({ proxy_id: id, outcome })
  }
  if (!dryRun && counts.marked) {
    const flushed = await proxyPool.flushConfirmed()
    if (!flushed.ok) return { ok: false, error: flushed.error, dry_run: false, counts, results }
  }
  return { ok: true, dry_run: dryRun, counts, results }
}
